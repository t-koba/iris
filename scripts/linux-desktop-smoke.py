#!/usr/bin/env python3
"""Observe startup of the release AppDir and installed DEB under private Xvfb."""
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
ENTRYPOINTS = {"appdir": f"{APPDIR}/AppRun", "deb": "/usr/bin/Iris"}
cancelled = None


class SmokeError(ValueError):
    """A startup failure safe to include in the retained report."""


def require(condition, detail):
    if not condition:
        raise SmokeError(detail)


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


def visible_windows(pid, env, timeout):
    # On the dedicated display without a window manager, the app window is a
    # root child. xdotool matches IsViewable, _NET_WM_PID and the Iris title.
    result = subprocess.run(["xdotool", "search", "--onlyvisible", "--all", "--maxdepth", "1",
                             "--pid", str(pid), "--name", r"^Iris($| — )"], env=env,
                            timeout=timeout, text=True, stdin=subprocess.DEVNULL, capture_output=True)
    if result.returncode == 1 and not result.stderr and not result.stdout:
        return set()
    windows = result.stdout.split()
    require(result.returncode == 0 and windows and all(w.isascii() and w.isdecimal() for w in windows),
            "could not query visible Iris X11 windows")
    return set(windows)


def drain_stderr(fd, stopped, prefix):
    # Keep draining after the prefix fills so a noisy child can still start.
    # Nonblocking reads let us stop even if a helper still holds the pipe open.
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
            prefix.extend(chunk[:MAX_STDERR_BYTES + 1 - len(prefix)])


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
    (sample / "example.txt").write_text("Iris release startup fixture\n", encoding="utf-8")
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
    reader = Thread(target=drain_stderr, args=(child.stderr.fileno(), stopped, stderr))
    try:
        reader.start()
        first_seen = {}
        deadline = start + timeout
        while (remaining := deadline - time.monotonic()) > 0:
            check_cancelled()
            check_alive()
            windows = visible_windows(child.pid, env, min(2, remaining))
            now = time.monotonic()
            check_alive()
            first_seen = {window: first_seen.get(window, now) for window in windows}
            for since in first_seen.values():
                if now <= deadline and now - since >= visible:
                    return {"elapsed_seconds": round(now - start, 3), "visible_seconds": round(now - since, 3)}
            time.sleep(max(0, min(0.2, deadline - now)))
        raise SmokeError("timed out waiting for a sustained visible Iris window")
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
    parser.add_argument("phase", choices=ENTRYPOINTS)
    for name in ("archive", "deb", "report"):
        parser.add_argument(name, type=Path)
    parser.add_argument("--timeout-seconds", type=int, default=45)
    parser.add_argument("--visible-seconds", type=int, default=2)
    args = parser.parse_args()
    if not 0 < args.visible_seconds < args.timeout_seconds <= 120:
        parser.error("require 0 < visible seconds < timeout seconds <= 120")
    for sig in (signal.SIGHUP, signal.SIGINT, signal.SIGTERM):
        signal.signal(sig, interrupted)
    return 0 if rehearse(args.phase, args.archive, args.deb, args.report,
                          args.timeout_seconds, args.visible_seconds) else 1


if __name__ == "__main__":
    raise SystemExit(main())
