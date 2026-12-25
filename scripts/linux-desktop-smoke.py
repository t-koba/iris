#!/usr/bin/env python3
"""Exercise the malformed JPEG XL preview in release binaries and packages under private Xvfb."""
import argparse
from contextlib import suppress
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import select
import signal
import stat
import subprocess
import tarfile
import tempfile
from threading import Event, Thread
import time

APPDIR = "Iris.AppDir"
# These bounds exceed current release payloads while keeping hashing/extraction finite.
MAX_ARTIFACT_BYTES = 512 << 20
MAX_ARCHIVE_MEMBERS = 4096
MAX_ARCHIVE_CONTENT_BYTES = 1 << 30
MAX_STDERR_BYTES = 4096
MAX_DIAGNOSTIC_WINDOWS = 8
MAX_X11_OUTPUT_BYTES = 32 << 10
IRIS_TITLE = r"^Iris($| — )"
ENTRYPOINTS = {"appdir": f"{APPDIR}/AppRun", "deb": "/usr/bin/Iris"}
JXL_PANIC_CORPUS = (Path(__file__).resolve().parents[1]
                    / "crates/thumb-preview/fuzz/corpus/image_sniff/jxl_renderer_panic")
JXL_PANIC_BYTES = bytes.fromhex("ff0aff0a02000701d50048")
JXL_PANIC_MARKER = b"index out of bounds: the len is 4 but the index is 4"
cancelled = None


class SmokeError(ValueError):
    """A startup failure safe to include in the retained report."""


class StartupTimeout(SmokeError):
    def __init__(self, windows):
        super().__init__("timed out waiting for a sustained visible Iris window")
        self.windows = windows


def require(condition, detail):
    if not condition:
        raise SmokeError(detail)


def pinned_jxl_panic_sample():
    try:
        data = JXL_PANIC_CORPUS.read_bytes()
    except OSError:
        raise SmokeError("pinned JPEG XL fuzz input is missing") from None
    require(data == JXL_PANIC_BYTES, "pinned JPEG XL fuzz input changed")
    return data


def fingerprint(path):
    initial = path.lstat()
    require(stat.S_ISREG(initial.st_mode) and 0 < initial.st_size <= MAX_ARTIFACT_BYTES,
            "release artifact is not a bounded regular file")
    digest, remaining = hashlib.sha256(), initial.st_size
    with path.open("rb") as stream:
        opened = os.fstat(stream.fileno())
        require(stat.S_ISREG(opened.st_mode) and (opened.st_dev, opened.st_ino, opened.st_size)
                == (initial.st_dev, initial.st_ino, initial.st_size), "release artifact changed while opening")
        while remaining:
            chunk = stream.read(min(1024 * 1024, remaining))
            require(bool(chunk), "release artifact was truncated while hashing")
            digest.update(chunk)
            remaining -= len(chunk)
        require(not stream.read(1), "release artifact grew while hashing")
        final = os.fstat(stream.fileno())
        require((final.st_dev, final.st_ino, final.st_size, final.st_mtime_ns)
                == (opened.st_dev, opened.st_ino, opened.st_size, opened.st_mtime_ns),
                "release artifact changed while hashing")
    return {"name": path.name, "sha256": digest.hexdigest(), "bytes": initial.st_size}


def artifacts(archive, deb):
    return {"appdir": fingerprint(archive), "deb": fingerprint(deb)}


def safe_component(name):
    return name.isprintable() and "\\" not in name and "/" not in name and name not in ("", ".", "..")


def extract_appdir(path, destination):
    # The packager emits a single tree, with relative sibling links for libav.
    # Reject hard links, special files, aliased paths and links used as parents
    # before writing anything. The data filter also strips unsafe metadata.
    with tarfile.open(path, mode="r:gz") as archive:
        members = {}
        uncompressed = 0
        for member in archive:
            require(len(members) < MAX_ARCHIVE_MEMBERS, "AppDir archive has too many entries")
            parts = tuple(member.name.split("/"))
            require(parts[0] == APPDIR and all(safe_component(part) for part in parts),
                    "unsafe AppDir member path")
            require(parts not in members, "duplicate AppDir member path")
            require(member.type in (tarfile.REGTYPE, tarfile.AREGTYPE, tarfile.DIRTYPE,
                                    tarfile.SYMTYPE) and not member.issparse(),
                    "unsupported AppDir member type")
            if member.isfile():
                require(0 <= member.size <= MAX_ARCHIVE_CONTENT_BYTES - uncompressed,
                        "AppDir archive exceeds its extraction budget")
                uncompressed += member.size
            members[parts] = member
        for parts, member in members.items():
            if len(parts) > 1:
                parent = members.get(parts[:-1])
                require(parent is not None and parent.isdir(), "invalid AppDir member parent")
            if member.issym():
                seen = {parts[-1]}
                while member.issym():
                    target = member.linkname
                    require(safe_component(target) and target not in seen, "unsafe AppDir symlink")
                    seen.add(target)
                    member = members.get((*parts[:-1], target))
                    require(member is not None, "dangling AppDir symlink")
                require(member.isfile(), "AppDir symlink does not target a regular file")
        entry = members.get((APPDIR, "AppRun"))
        require(entry is not None and entry.isfile() and entry.mode & 0o100,
                "missing regular executable AppRun")
        archive.extractall(destination, members.values(), filter="data")
    return destination / ENTRYPOINTS["appdir"]


def launch_env(work):
    display = os.environ.get("DISPLAY", "")
    authority = os.environ.get("XAUTHORITY")
    require(re.fullmatch(r":[0-9]+(?:\.0)?", display) and authority,
            "the smoke requires a private local xvfb-run display")
    env = {"PATH": "/usr/bin:/bin", "LC_ALL": "C.UTF-8", "DISPLAY": display,
           "XAUTHORITY": authority, "LIBGL_ALWAYS_SOFTWARE": "1"}
    for name in ("HOME", "TMPDIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME",
                 "XDG_STATE_HOME", "XDG_RUNTIME_DIR"):
        directory = work / name.lower()
        directory.mkdir(mode=0o700)
        env[name] = str(directory)
    # Keep only system GTK/MIME data available; no runner-user config or data.
    env["XDG_CONFIG_DIRS"] = "/etc/xdg"
    env["XDG_DATA_DIRS"] = "/usr/local/share:/usr/share"
    # Do not inherit Wayland, agents, proxy settings, credentials or D-Bus.
    env["DBUS_SESSION_BUS_ADDRESS"] = env["DBUS_SYSTEM_BUS_ADDRESS"] = f"unix:path={work}/no-bus"
    return env


def display_details(env):
    info = subprocess.check_output(["xdpyinfo"], env=env, timeout=3, text=True,
                                   stdin=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    screen = re.search(r"default screen number:\s+(\d+)", info)
    size = re.search(r"dimensions:\s+(\d+)x(\d+) pixels", info)
    depth = re.search(r"depth of root window:\s+(\d+) planes", info)
    require(screen and size and depth, "could not identify the Xvfb screen")
    return {"server": "Xvfb", "display": env["DISPLAY"], "screen": int(screen[1]),
            "width": int(size[1]), "height": int(size[2]), "depth": int(depth[1])}


def matches_iris_title(title):
    return title is not None and bool(re.match(IRIS_TITLE.encode(), title.removesuffix(b"\n")))


def visible_windows(pid, env, timeout):
    # Search by visibility and process only. xdotool's combined name/PID
    # search missed a window whose independent title and PID probes both match.
    deadline = time.monotonic() + timeout
    try:
        result = subprocess.run(["xdotool", "search", "--onlyvisible", "--all", "--maxdepth", "1",
                                 "--pid", str(pid)], env=env, timeout=timeout, text=True,
                                stdin=subprocess.DEVNULL, capture_output=True)
    except subprocess.TimeoutExpired:
        return set()
    if result.returncode == 1 and not result.stderr and not result.stdout:
        return set()
    windows = result.stdout.split()
    require(result.returncode == 0 and windows and all(w.isascii() and w.isdecimal() for w in windows),
            "could not query visible Iris X11 windows")
    matches = set()
    for window in windows:
        if cancelled is not None or time.monotonic() >= deadline:
            break
        title = x11_probe(("xdotool", "getwindowname", window), env, deadline)
        if matches_iris_title(title):
            matches.add(window)
    return matches


def x11_probe(command, env, deadline):
    # A single tool cannot monopolize the shared budget. Bound stdout in memory
    # and never collect stderr: even a failed probe may print a private title.
    deadline = min(deadline, time.monotonic() + 0.25)
    if cancelled is not None or time.monotonic() >= deadline:
        return None
    try:
        with subprocess.Popen(command, env=env, stdin=subprocess.DEVNULL,
                              stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, bufsize=0) as probe:
            try:
                output = bytearray()
                while (remaining := deadline - time.monotonic()) > 0:
                    if not select.select([probe.stdout], [], [], remaining)[0]:
                        break
                    chunk = probe.stdout.read(MAX_X11_OUTPUT_BYTES + 1 - len(output))
                    if not chunk:
                        if probe.wait(timeout=max(0, deadline - time.monotonic())) == 0:
                            return bytes(output)
                        break
                    output.extend(chunk)
                    if len(output) > MAX_X11_OUTPUT_BYTES:
                        break
            finally:
                if probe.returncode is None:
                    probe.kill()
    except (OSError, ValueError, subprocess.SubprocessError):
        pass
    return None


def x11_timeout_diagnostic(pid, env):
    deadline = time.monotonic() + 2

    def probe(*command):
        return x11_probe(command, env, deadline)

    snapshot = {"count": 0, "truncated": False, "windows": []}
    # xwininfo can list even untitled root children (there is no WM under
    # Xvfb). Only use its structural fields; names never enter the report.
    tree = probe("xwininfo", "-root", "-children")
    if tree is None:
        return dict(snapshot, count=None, truncated=True)
    ids = dict.fromkeys(int(match, 16) for match in
                        re.findall(rb"(?m)^[ 	]+(0x[0-9a-fA-F]{1,8})(?=[ 	])", tree))
    # Count reports a lower bound when a probe fails, the deadline is reached,
    # or one extra visible window confirms that the sample is truncated.
    for window in ids:
        if cancelled is not None or time.monotonic() >= deadline:
            snapshot["truncated"] = True
            break
        wid = hex(window)
        attributes = probe("xwininfo", "-id", wid, "-stats") or b""
        states = re.findall(rb"(?m)^  Map State: (Is\w+)$", attributes)
        if not states or states[-1] not in (b"IsViewable", b"IsUnviewable", b"IsUnMapped"):
            snapshot["truncated"] = True
            continue
        if states[-1] != b"IsViewable":
            continue
        snapshot["count"] += 1
        if len(snapshot["windows"]) == MAX_DIAGNOSTIC_WINDOWS:
            snapshot["truncated"] = True
            break
        title = probe("xdotool", "getwindowname", str(window))
        prop = probe("xprop", "-id", wid, "-notype", "-len", "4", "_NET_WM_PID")
        match = re.fullmatch(rb"_NET_WM_PID = ([1-9][0-9]{0,9})\n?", prop or b"")
        advertised_pid = int(match[1]) if match else None
        same_group = None
        if advertised_pid is not None and advertised_pid <= 2**31 - 1:
            # The application was started in its own session and its leader
            # is still unreaped. The property is advisory, not proof of ownership.
            with suppress(OSError):
                same_group = os.getpgid(advertised_pid) == pid
        title_matches = None if title is None else matches_iris_title(title)
        snapshot["windows"].append({
            "id": wid,
            "title_matches": title_matches,
            "pid_matches": None if prop is None else advertised_pid == pid,
            "in_process_group": same_group,
        })
    return snapshot


def drain_stderr(fd, stopped, prefix, decoder_panic_seen):
    # Keep draining after the prefix fills so a noisy child can still start.
    # Nonblocking reads let us stop even if a helper still holds the pipe open.
    marker_tail = b""
    with suppress(OSError):
        os.set_blocking(fd, False)
        poller = select.poll()
        poller.register(fd, select.POLLIN)
        while not stopped.is_set() or len(prefix) <= MAX_STDERR_BYTES:
            try:
                chunk = os.read(fd, 64 * 1024)
            except BlockingIOError:
                if stopped.is_set():
                    break
                poller.poll(50)
                continue
            if not chunk:
                break
            if not decoder_panic_seen.is_set():
                candidate = marker_tail + chunk
                if JXL_PANIC_MARKER in candidate:
                    decoder_panic_seen.set()
                marker_tail = candidate[-(len(JXL_PANIC_MARKER) - 1):]
            prefix.extend(chunk[:MAX_STDERR_BYTES + 1 - len(prefix)])


def send_window_keys(window, env, *keys):
    commands = (("windowfocus", "--sync", window),
                *(('key', '--clearmodifiers', key) for key in keys))
    for command in commands:
        try:
            result = subprocess.run(["xdotool", *command], env=env, timeout=2,
                                    stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                    stderr=subprocess.DEVNULL)
        except (OSError, subprocess.SubprocessError):
            raise SmokeError("could not interact with the Iris window") from None
        require(result.returncode == 0, "could not interact with the Iris window")


def request_malformed_preview(window, env):
    send_window_keys(window, env, "End", "space")


def close_malformed_preview(window, env):
    send_window_keys(window, env, "Escape")


def stderr_diagnostic(prefix, work, authority):
    truncated = len(prefix) > MAX_STDERR_BYTES
    text = bytes(prefix[:MAX_STDERR_BYTES])
    if truncated:
        # A partial last line could contain only the beginning of a private path.
        text = text[:text.rfind(b"\n") + 1]
    authority = Path(authority)
    paths = {work, work.resolve(), Path.cwd(), authority}
    if authority.parent.name.startswith("xvfb-run."):
        paths.add(authority.parent)
    if home := os.environ.get("HOME"):
        paths.add(Path(home))
    for path in sorted((os.fsencode(path) for path in paths if path.is_absolute() and path.parent != path),
                       key=len, reverse=True):
        text = text.replace(path, b"<redacted>")
    return {"stderr": text[:MAX_STDERR_BYTES].decode("utf-8", errors="replace"),
            "stderr_truncated": truncated or len(text) > MAX_STDERR_BYTES}


def sustain_window(executable, work, env, timeout, visible, stderr):
    sample = work / "sample"
    sample.mkdir()
    # One entry makes End select the pinned sample before Space opens Quick Look.
    (sample / "malformed.jxl").write_bytes(pinned_jxl_panic_sample())
    start = time.monotonic()
    try:
        child = subprocess.Popen([executable, sample], cwd=sample, env=env, start_new_session=True,
                                 stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                 stderr=subprocess.PIPE)
    except OSError:
        raise SmokeError("could not launch Iris entrypoint") from None

    def check_alive():
        # Observe exit without reaping; keep the process-group ID reserved
        # until we've terminated the group, including any helpers it spawned.
        status = os.waitid(os.P_PID, child.pid, os.WEXITED | os.WNOHANG | os.WNOWAIT)
        if status is not None:
            number = status.si_status
            if status.si_code == os.CLD_EXITED:
                reason = f"exited with code {number}"
            else:  # WEXITED also reports CLD_KILLED and CLD_DUMPED.
                reason = f"terminated by signal {number}"
                with suppress(ValueError):
                    reason += f" ({signal.Signals(number).name})"
            raise SmokeError(f"Iris {reason} before sustaining a visible window")

    stopped = Event()
    decoder_panic_seen = Event()
    reader = Thread(target=drain_stderr, args=(child.stderr.fileno(), stopped, stderr,
                                                decoder_panic_seen))
    try:
        reader.start()
        first_seen = {}
        after_panic = {}
        preview_requested = False
        preview_window = None
        preview_closed = False
        saw_window = False
        deadline = start + timeout
        while (remaining := deadline - time.monotonic()) > 0:
            check_cancelled()
            check_alive()
            windows = visible_windows(child.pid, env, min(2, remaining))
            now = time.monotonic()
            check_alive()
            saw_window = saw_window or bool(windows)
            first_seen = {window: first_seen.get(window, now) for window in windows}
            if not preview_requested and any(now - since >= visible for since in first_seen.values()):
                preview_window = sorted(windows)[0]
                request_malformed_preview(preview_window, env)
                preview_requested = True
            if preview_requested and decoder_panic_seen.is_set():
                if not preview_closed:
                    close_malformed_preview(preview_window, env)
                    preview_closed = True
                    now = time.monotonic()
                    after_panic.clear()
                after_panic = {window: after_panic.get(window, now) for window in windows}
                for since in after_panic.values():
                    if now - since >= visible:
                        return {"elapsed_seconds": round(now - start, 3),
                                "visible_seconds": round(now - since, 3),
                                "preview_requested": True, "decoder_panic_observed": True,
                                "preview_closed": True}
            time.sleep(max(0, min(0.2, deadline - now)))
        diagnostic = x11_timeout_diagnostic(child.pid, env)
        check_cancelled()
        check_alive()
        if not saw_window or not preview_requested:
            raise StartupTimeout(diagnostic)
        if not decoder_panic_seen.is_set():
            raise SmokeError("malformed JPEG XL preview did not reach the decoder")
        raise StartupTimeout(diagnostic)
    finally:
        # There is no user data to save. Kill the group before reaping its
        # leader so even a launcher that exited early can't strand helpers.
        try:
            with suppress(ProcessLookupError):
                os.killpg(child.pid, signal.SIGKILL)
            child.wait(timeout=3)
        finally:
            stopped.set()
            if reader.ident is not None:
                reader.join()
            child.stderr.close()


def host_details():
    host = platform.uname()
    require(host.system == "Linux", "Linux desktop startup requires Linux")
    distro = platform.freedesktop_os_release()
    return {"distro": distro["ID"], "distro_version": distro.get("VERSION_ID"),
            "kernel": host.release, "arch": host.machine}


def rehearse_binary(executable, output, timeout, visible):
    report = {"schema": 1, "status": "pending", "host": None, "binary": None,
              "timeout_seconds": timeout, "required_visible_seconds": visible,
              "launch": {"entrypoint": "release binary", "status": "not_run"}}
    launch = report["launch"]
    stderr = bytearray()
    work = env = None
    try:
        executable = Path(os.path.abspath(executable))
        measured = fingerprint(executable)
        require(os.access(executable, os.X_OK), "release binary is not executable")
        report.update(host=host_details(), binary=measured)
        check_cancelled()
        with tempfile.TemporaryDirectory(prefix="iris-desktop-") as scratch:
            work = Path(scratch)
            env = launch_env(work)
            launch["display"] = display_details(env)
            check_cancelled()
            launch.update(sustain_window(executable, work, env, timeout, visible, stderr))
        require(fingerprint(executable) == measured, "release binary changed during startup")
        check_cancelled()
        launch["status"] = "passed"
        report["status"] = "passed"
    except (SmokeError, OSError, subprocess.SubprocessError) as error:
        launch.update(status="failed", detail=str(error) if isinstance(error, SmokeError)
                      else f"desktop smoke failed ({type(error).__name__})")
        if isinstance(error, StartupTimeout):
            launch["x11_timeout"] = error.windows
        if stderr and work is not None and env is not None:
            launch.update(stderr_diagnostic(stderr, work, env["XAUTHORITY"]))
        report["status"] = "failed"
    output = Path(output)
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(json.dumps(report, separators=(",", ":")) + "\n", encoding="utf-8")
    detail = " (decoder panic observed and contained)" if launch.get("decoder_panic_observed") else ""
    if "detail" in launch:
        detail = f" ({launch['detail']})"
    digest = report["binary"]["sha256"] if report["binary"] else "unavailable"
    print(f"release binary {digest}: {launch['status']}{detail}", flush=True)
    return launch["status"] == "passed"


def rehearse(phase, archive, deb, output, timeout, visible):
    if phase == "appdir":
        report = {"schema": 1, "status": "pending", "host": None, "artifacts": None,
                  "timeout_seconds": timeout, "required_visible_seconds": visible,
                  "launches": {key: {"entrypoint": entry, "status": "not_run"}
                               for key, entry in ENTRYPOINTS.items()}}
    else:
        report = json.loads(output.read_text(encoding="utf-8"))
    launch = report["launches"][phase]
    stderr = bytearray()
    try:
        measured = artifacts(archive, deb)
        host = host_details()
        if phase == "appdir":
            report.update(host=host, artifacts=measured)
        else:
            require(report["status"] == "pending" and report["launches"]["appdir"]["status"] == "passed"
                    and launch["status"] == "not_run" and report["host"] == host
                    and report["timeout_seconds"] == timeout and report["required_visible_seconds"] == visible,
                    "AppRun startup evidence is missing or inconsistent")
            require(measured == report["artifacts"], "Linux release artifact bytes changed")
        check_cancelled()
        with tempfile.TemporaryDirectory(prefix="iris-desktop-") as scratch:
            work = Path(scratch)
            executable = extract_appdir(archive, work) if phase == "appdir" else Path(ENTRYPOINTS[phase])
            env = launch_env(work)
            launch["display"] = display_details(env)
            check_cancelled()
            launch.update(sustain_window(executable, work, env, timeout, visible, stderr))
        # Reject changed source bytes even if the app itself started successfully.
        require(artifacts(archive, deb) == measured, "Linux release artifact bytes changed during startup")
        check_cancelled()
        launch["status"] = "passed"
        if phase == "deb":
            report["status"] = "passed"
    except (SmokeError, OSError, tarfile.TarError, subprocess.SubprocessError, EOFError) as error:
        launch.update(status="failed", detail=str(error) if isinstance(error, SmokeError)
                      else f"desktop smoke failed ({type(error).__name__})")
        if isinstance(error, StartupTimeout):
            launch["x11_timeout"] = error.windows
        if stderr:
            launch.update(stderr_diagnostic(stderr, work, env["XAUTHORITY"]))
        report["status"] = "failed"
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(json.dumps(report, separators=(",", ":")) + "\n", encoding="utf-8")
    print(f"{launch['entrypoint']}: {launch['status']}"
          + (f" ({launch['detail']})" if "detail" in launch else ""), flush=True)
    return launch["status"] == "passed"


def interrupted(signum, _frame):
    # Don't raise asynchronously while spawning or reaping a process.
    global cancelled
    cancelled = signum


def check_cancelled():
    if cancelled is not None:
        raise SmokeError(f"desktop smoke interrupted by signal {cancelled}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("phase", choices=(*ENTRYPOINTS, "binary"))
    parser.add_argument("paths", nargs="+", type=Path)
    parser.add_argument("--timeout-seconds", type=int, default=45)
    parser.add_argument("--visible-seconds", type=int, default=2)
    args = parser.parse_args()
    expected_paths = 2 if args.phase == "binary" else 3
    if len(args.paths) != expected_paths:
        parser.error(f"{args.phase} phase requires {expected_paths} path arguments")
    if not 0 < args.visible_seconds < args.timeout_seconds <= 120:
        parser.error("require 0 < visible seconds < timeout seconds <= 120")
    for sig in (signal.SIGHUP, signal.SIGINT, signal.SIGTERM):
        signal.signal(sig, interrupted)
    if args.phase == "binary":
        return 0 if rehearse_binary(*args.paths, args.timeout_seconds, args.visible_seconds) else 1
    return 0 if rehearse(args.phase, *args.paths, args.timeout_seconds, args.visible_seconds) else 1


if __name__ == "__main__":
    raise SystemExit(main())
