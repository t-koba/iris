#!/usr/bin/env python3
"""Rehearse the exact release PKG on the clean system target and observe Iris's GUI."""

import argparse
from contextlib import contextmanager, suppress
import hashlib
import json
import os
import re
from pathlib import Path
import selectors
import shutil
import signal
import subprocess
import sys
import tempfile
import time

PKG_NAME = "Iris-macos.pkg"
PACKAGE_ID = "dev.tk.iris"
SYSTEM_APP = Path("/Applications/Iris.app")
SYSTEM_EXECUTABLE_RELATIVE = Path("Contents/MacOS/Iris")
MAX_OUTPUT = 16 * 1024


class SmokeError(Exception):
    pass


@contextmanager
def process(argv, work, env, output):
    child = subprocess.Popen(argv, cwd=work, env=env, stdin=subprocess.DEVNULL,
                             stdout=output, stderr=subprocess.STDOUT, start_new_session=True)
    try:
        yield child
    finally:
        if child.stdout is not None:
            child.stdout.close()
        if child.returncode is None:
            # Give sudo a chance to forward termination to its installer child.
            with suppress(ProcessLookupError):
                os.killpg(child.pid, signal.SIGTERM)
            try:
                child.wait(timeout=2)
            except subprocess.TimeoutExpired:
                with suppress(ProcessLookupError):
                    os.killpg(child.pid, signal.SIGKILL)
                child.wait(timeout=3)


def command(argv, work, env, seconds=45, allowed=(0,)):
    deadline = time.monotonic() + seconds
    data = bytearray()
    with process(argv, work, env, subprocess.PIPE) as child, selectors.DefaultSelector() as ready:
        ready.register(child.stdout, selectors.EVENT_READ)
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not ready.select(remaining):
                raise SmokeError(f"command timed out after {seconds}s")
            chunk = os.read(child.stdout.fileno(), min(4096, MAX_OUTPUT + 1 - len(data)))
            if not chunk:
                break
            data.extend(chunk)
            if len(data) > MAX_OUTPUT:
                raise SmokeError(f"command exceeded {MAX_OUTPUT} output bytes")
        try:
            code = child.wait(timeout=max(0, deadline - time.monotonic()))
        except subprocess.TimeoutExpired:
            raise SmokeError(f"command timed out after {seconds}s") from None
    output = data.decode("utf-8", errors="replace").strip()
    if code not in allowed:
        raise SmokeError(f"command exited {code}: {output}")
    return code, output


def bind_package(pkg, report):
    if pkg.name != PKG_NAME or pkg.is_symlink() or not pkg.is_file() or not pkg.stat().st_size:
        raise SmokeError(f"expected a non-empty regular {PKG_NAME}")
    with pkg.open("rb") as handle:
        digest = hashlib.file_digest(handle, "sha256").hexdigest()
    report["pkg_sha256"] = digest
    with pkg.with_suffix(".pkg.sha256").open("rb") as handle:
        # Compare to the checksum from the same release-macos upload, not to a new package.
        if handle.read(128) != f"{digest}  {PKG_NAME}\n".encode("ascii"):
            raise SmokeError("PKG SHA-256 differs from the staged release checksum")


def package_receipt_exists(work, env):
    pattern = f"^{re.escape(PACKAGE_ID)}$"
    code, output = command(["/usr/sbin/pkgutil", f"--pkgs={pattern}"], work, env,
                           allowed=(0, 1))
    if code == 1:
        if not output:
            return False
        raise SmokeError("package receipt query failed")
    receipts = output.splitlines()
    if not receipts:
        return False
    if receipts == [PACKAGE_ID]:
        return True
    raise SmokeError("unexpected package receipt query result")


def startup(binary, probe, work, env, seconds):
    # This is the ordinary installed GUI with a synthetic directory argument.
    # Discard application output; use WindowServer, not app logs or survival alone, as evidence.
    with process([binary, work / "sample"], work, env, subprocess.DEVNULL) as child:
        deadline = time.monotonic() + seconds
        visible = False
        while time.monotonic() < deadline:
            if child.poll() is not None:
                raise SmokeError(f"Iris exited {child.returncode} before completing GUI startup")
            code, _ = command([probe, str(child.pid)], work, env,
                              seconds=min(3, max(0, deadline - time.monotonic())), allowed=(0, 1, 2))
            if code == 2:
                raise SmokeError("WindowServer window list unavailable in the runner session")
            if code == 0 and visible and child.poll() is None:
                return
            visible = code == 0
            time.sleep(min(1, max(0, deadline - time.monotonic())))
        raise SmokeError(f"Iris did not sustain an on-screen window within {seconds}s")


def isolated_env(work):
    return {"PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "LANG": "en_US.UTF-8",
            "HOME": str(work / "home"), "TMPDIR": str(work / "tmp") + "/"}


def uninstall(work, env):
    # Remove only the exact bundle and receipt installed above; nothing else.
    if SYSTEM_APP.exists() or SYSTEM_APP.is_symlink():
        command(["/usr/bin/sudo", "-n", "/bin/rm", "-rf", SYSTEM_APP], work, env, seconds=60)
    if package_receipt_exists(work, env):
        command(["/usr/bin/sudo", "-n", "/usr/sbin/pkgutil", "--forget", PACKAGE_ID],
                work, env, seconds=30)
    if SYSTEM_APP.exists() or SYSTEM_APP.is_symlink():
        raise SmokeError("installed app still present after uninstall")
    if package_receipt_exists(work, env):
        raise SmokeError("installed package receipt still present after uninstall")


def rehearse(pkg, work, report, startup_seconds):
    for name in ("home", "tmp", "sample"):
        (work / name).mkdir()
    (work / "sample" / "sample.txt").write_text("Iris installer rehearsal\n", encoding="utf-8")
    env = isolated_env(work)
    probe = work / "window-probe"
    report["phase"] = "runner"
    for field, option in (("macos_version", "-productVersion"), ("macos_build", "-buildVersion")):
        _, report[field] = command(["/usr/bin/sw_vers", option], work, env)
    report["phase"] = "package binding"
    bind_package(pkg, report)
    report["phase"] = "window probe build"
    source = Path(__file__).with_name("macos-installer-window.swift").resolve()
    command(["/usr/bin/xcrun", "swiftc", "-module-cache-path", work / "swift-cache",
             source, "-o", probe], work, env)
    report["phase"] = "preflight"
    if SYSTEM_APP.exists() or SYSTEM_APP.is_symlink():
        raise SmokeError("refusing to install: /Applications/Iris.app already exists on this runner")
    if package_receipt_exists(work, env):
        raise SmokeError(f"refusing to install: package receipt {PACKAGE_ID} already exists on this runner")
    report["phase"] = "install"
    try:
        # Installer requires root; Iris itself always runs as the unprivileged runner user.
        command(["/usr/bin/sudo", "-n", "/usr/bin/env", "-i",
                 *(f"{key}={value}" for key, value in env.items()),
                 "/usr/sbin/installer", "-pkg", pkg, "-target", "/"], work, env, seconds=120)
        if not package_receipt_exists(work, env):
            raise SmokeError("installer completed without creating the expected package receipt")
        report["phase"] = "installed executable"
        if SYSTEM_APP.is_symlink() or not SYSTEM_APP.is_dir():
            raise SmokeError("installed app missing or redirected: /Applications/Iris.app")
        binary = SYSTEM_APP / SYSTEM_EXECUTABLE_RELATIVE
        if not binary.is_file() or binary.resolve() != binary or not os.access(binary, os.X_OK):
            raise SmokeError("installed executable missing, redirected or not executable: "
                             "/Applications/Iris.app/Contents/MacOS/Iris")
        report["installed_executable"] = (SYSTEM_APP / SYSTEM_EXECUTABLE_RELATIVE).as_posix()
        report["package_id"] = PACKAGE_ID
        report["phase"] = "GUI startup"
        startup(binary, probe, work, env, startup_seconds)
        report["startup"] = "observed on-screen Iris window"
    except (SmokeError, OSError) as exc:
        # Always attempt to remove the exact install even when verification or GUI fails.
        origin = report.get("phase", "installed executable")
        try:
            report["phase"] = "uninstall"
            uninstall(work, env)
        except (SmokeError, OSError) as uninstall_exc:
            raise SmokeError(f"uninstall after failure also failed: {uninstall_exc}") from uninstall_exc
        report["phase"] = origin
        raise
    report["phase"] = "uninstall"
    uninstall(work, env)


def cleanup(work):
    shutil.rmtree(work)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pkg", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--startup-seconds", type=int, default=30)
    args = parser.parse_args()
    if args.startup_seconds <= 0:
        parser.error("--startup-seconds must be positive")
    report = {"status": "fail", "phase": "runner"}
    work = None

    def describe(exc):
        text = str(exc)
        if work is not None:
            text = text.replace(str(work), "<scratch>")
        return text.replace(str(Path.cwd()), "<workspace>")[:MAX_OUTPUT]

    try:
        if sys.platform != "darwin" or os.geteuid() == 0:
            raise SmokeError("requires an unprivileged macOS runner with a GUI session")
        work = Path(tempfile.mkdtemp(prefix="iris-installer-", dir=os.environ["RUNNER_TEMP"])).resolve()
        # Keep the caller-supplied final component for the symlink check.
        pkg = args.pkg.absolute()
        rehearse(pkg, work, report, args.startup_seconds)
        report.update(status="pass", phase="complete")
    except (SmokeError, OSError, subprocess.TimeoutExpired, KeyError) as exc:
        report["error"] = describe(exc)
    finally:
        if work is not None:
            try:
                cleanup(work)
            except (SmokeError, OSError, subprocess.TimeoutExpired) as exc:
                if report["status"] == "pass":
                    report.update(status="fail", phase="cleanup")
                report["cleanup_error"] = describe(exc)
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(f"Iris macOS installer rehearsal: {report['status']} ({report['phase']})")
    return int(report["status"] != "pass")


if __name__ == "__main__":
    sys.exit(main())
