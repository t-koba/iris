#!/usr/bin/env python3
"""Rehearse visible Windows startup from verified setup or portable ZIP bytes.

Both paths check the exported package result and product inventory before
launching Iris.exe against a synthetic fixture. Only setup may contain
Inno Setup's generated uninstaller files.
"""

import argparse
import hashlib
import json
import os
import re
import stat
import subprocess
import sys
import tempfile
import time
import zipfile
import zlib
from pathlib import Path

MAX_INVENTORY_BYTES = 1 << 20
MAX_RESULT_BYTES = 1 << 16
MAX_ENTRIES = 256
MAX_NAME_LENGTH = 128
MAX_FILE_BYTES = 1 << 30
MAX_SETUP_BYTES = 1 << 29
MAX_ZIP_BYTES = 1 << 30  # Bound both the archive and its total extracted payload.
MAX_INSTALLER_OWNED_ENTRIES = 3
MAX_INSTALLER_OWNED_BYTES = 1 << 25
# Inno Setup writes these itself into {app}; they are never product files.
# A future helper must be added here with a reason and a test, not skipped by
# a wildcard or an "ignore the rest" rule.
INSTALLER_OWNED = frozenset({"unins000.exe", "unins000.dat", "unins000.msg"})
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
CHUNK_BYTES = 1 << 20
SETUP_NAME = "iris-windows-setup.exe"
ZIP_NAME = "Iris-windows.zip"
WINDOWS_DEVICES = re.compile(r"(?:CON|PRN|AUX|NUL|CONIN\$|CONOUT\$|COM[0-9]|LPT[0-9])", re.I)
IRIS_NAME = "Iris.exe"
STARTUP_PHASES = ("fixture_preparation", "startup", "child_reap", "fixture_cleanup")


def _require_regular(path, label):
    try:
        info = path.lstat()
    except FileNotFoundError:
        raise ValueError(f"{label} missing or not a regular file") from None
    if not stat.S_ISREG(info.st_mode) or (getattr(info, "st_file_attributes", 0)
                                         & stat.FILE_ATTRIBUTE_REPARSE_POINT):
        raise ValueError(f"{label} missing or not a regular file")


def _unique_object(pairs):
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ValueError("duplicate JSON key")
    return result


def _read_json(path, label, limit):
    path = Path(path)
    _require_regular(path, label)
    with path.open("rb") as stream:
        raw = stream.read(limit + 1)
    if not raw or len(raw) > limit:
        raise ValueError(f"{label} size out of bounds")
    try:
        value = json.loads(raw.decode("utf-8"), object_pairs_hook=_unique_object)
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise ValueError(f"{label} is not valid UTF-8 JSON") from exc
    if not isinstance(value, dict):
        raise ValueError(f"{label} must be a JSON object")
    return value, hashlib.sha256(raw).hexdigest()


def _valid_name(name):
    return (
        isinstance(name, str)
        and 0 < len(name) <= MAX_NAME_LENGTH
        and not name.endswith(".")  # Win32 strips trailing periods and spaces.
        and not WINDOWS_DEVICES.fullmatch(name.split(".", 1)[0].rstrip())
        and name == name.strip()
        and "/" not in name
        and "\\" not in name
        and all(0x20 <= ord(char) <= 0x7E and char not in "\"';:<>|?*" for char in name)
    )


def _hash_stream(stream, label, size, output=None):
    digest = hashlib.sha256()
    remaining = size
    while remaining:
        chunk = stream.read(min(CHUNK_BYTES, remaining))
        if not chunk:
            raise ValueError(f"{label} truncated while hashing")
        digest.update(chunk)
        if output is not None:
            output.write(chunk)
        remaining -= len(chunk)
    if stream.read(1):
        raise ValueError(f"{label} grew while hashing")
    return digest.hexdigest()


def _hash_open_file(stream, label, limit):
    size = os.fstat(stream.fileno()).st_size
    if not 0 < size <= limit:
        raise ValueError(f"{label} size out of bounds")
    return _hash_stream(stream, label, size), size


def _hash_file(path, label, limit):
    path = Path(path)
    _require_regular(path, label)
    with path.open("rb") as stream:
        return _hash_open_file(stream, label, limit)


def _load_inventory(path):
    data, digest = _read_json(path, "product inventory", MAX_INVENTORY_BYTES)
    files = data.get("files")
    if not isinstance(files, list) or not files or len(files) > MAX_ENTRIES:
        raise ValueError("product inventory entry count out of bounds")
    expected = {}
    for item in files:
        if not isinstance(item, dict):
            raise ValueError("product inventory entry is not an object")
        name = item.get("name")
        if not _valid_name(name):
            raise ValueError("unsafe product inventory name")
        key = name.lower()
        if key in INSTALLER_OWNED:
            raise ValueError(f"installer-owned file in product inventory: {name}")
        sha256 = item.get("sha256")
        size = item.get("bytes")
        if not isinstance(sha256, str) or not SHA256_RE.fullmatch(sha256):
            raise ValueError(f"invalid product inventory sha256: {name}")
        if isinstance(size, bool) or not isinstance(size, int) or not 0 < size <= MAX_FILE_BYTES:
            raise ValueError(f"invalid product inventory byte count: {name}")
        if key in expected:
            raise ValueError(f"duplicate product inventory name: {name}")
        expected[key] = (name, sha256, size)
    if expected.get(IRIS_NAME.lower(), (None,))[0] != IRIS_NAME:
        raise ValueError("Iris.exe missing from product inventory")
    return expected, digest


def _load_result(path, expected):
    data, _ = _read_json(path, "release result", MAX_RESULT_BYTES)
    if data.get("status") != "pass":
        raise ValueError("release result is not pass")
    entries = data.get("entries")
    if not isinstance(entries, list) or len(entries) != len(expected):
        raise ValueError("release result entry count differs from inventory")
    if any(not _valid_name(name) for name in entries) or set(entries) != {row[0] for row in expected.values()}:
        raise ValueError("release result entries differ from inventory")
    return data


def verify_install(install_dir, inventory_path, result_path, setup_path):
    """Return a bound pass record or raise ValueError on any failed gate."""
    expected, inventory_digest = _load_inventory(inventory_path)
    result = _load_result(result_path, expected)
    expected_sha256, expected_bytes = result.get("installer_sha256"), result.get("installer_bytes")
    if not isinstance(expected_sha256, str) or not SHA256_RE.fullmatch(expected_sha256):
        raise ValueError("invalid exported installer sha256")
    if type(expected_bytes) is not int or not 0 < expected_bytes <= MAX_SETUP_BYTES:
        raise ValueError("invalid exported installer byte count")
    setup_path = Path(setup_path)
    if setup_path.name.lower() != SETUP_NAME:
        raise ValueError("setup file is not Iris-windows-setup.exe")
    setup_sha256, setup_bytes = _hash_file(setup_path, "setup", MAX_SETUP_BYTES)
    if setup_sha256 != expected_sha256 or setup_bytes != expected_bytes:
        raise ValueError("Iris-windows-setup.exe differs from exported installer")

    install_dir = Path(install_dir)
    if install_dir.is_symlink() or install_dir.is_junction() or not install_dir.is_dir():
        raise ValueError("clean install directory missing or not a directory")
    seen = set()
    installer_owned = []
    matched = 0
    with os.scandir(install_dir) as entries:
        for entry in entries:
            name = entry.name
            if not _valid_name(name):
                raise ValueError("unsafe installed entry name")
            key = name.lower()
            if key in seen:
                raise ValueError(f"duplicate installed entry: {name}")
            seen.add(key)
            if entry.is_dir(follow_symlinks=False) or not entry.is_file(follow_symlinks=False):
                raise ValueError(f"unexpected installed directory or link: {name}")
            if key in INSTALLER_OWNED:
                digest, size = _hash_file(entry.path, f"installer-owned {name}", MAX_INSTALLER_OWNED_BYTES)
                installer_owned.append({"name": name, "bytes": size, "sha256": digest})
                if len(installer_owned) > MAX_INSTALLER_OWNED_ENTRIES:
                    raise ValueError("too many installer-owned entries")
                continue
            item = expected.get(key)
            if item is None:
                raise ValueError(f"unexpected installed file: {name}")
            want_name, want_sha256, want_bytes = item
            if name != want_name:
                raise ValueError(f"installed name differs in case: {name}")
            digest, size = _hash_file(entry.path, f"product file {name}", MAX_FILE_BYTES)
            if size != want_bytes or digest != want_sha256:
                raise ValueError(f"installed product file differs: {name}")
            matched += 1
    missing = sorted(want_name for key, (want_name, _, _) in expected.items() if key not in seen)
    if missing:
        raise ValueError("missing installed product files: " + ",".join(missing[:8]))
    return {
        "status": "pass",
        "installer_sha256": setup_sha256,
        "inventory_sha256": inventory_digest,
        "product_entries": len(expected),
        "matched_entries": matched,
        "installer_owned": sorted(installer_owned, key=lambda row: row["name"]),
    }


def extract_portable(zip_path, inventory_path, result_path, destination):
    """Verify and extract into a new child directory of a private temporary root."""
    expected, inventory_digest = _load_inventory(inventory_path)
    result = _load_result(result_path, expected)
    expected_sha256 = result.get("zip_sha256")
    if not isinstance(expected_sha256, str) or not SHA256_RE.fullmatch(expected_sha256):
        raise ValueError("invalid exported ZIP sha256")
    if zip_path.name != ZIP_NAME:
        raise ValueError(f"portable package is not {ZIP_NAME}")
    if sum(row[2] for row in expected.values()) > MAX_ZIP_BYTES:
        raise ValueError("total product inventory bytes exceed portable extraction bound")
    _require_regular(zip_path, "portable ZIP")
    with zip_path.open("rb") as stream:
        zip_sha256, zip_bytes = _hash_open_file(stream, "portable ZIP", MAX_ZIP_BYTES)
        if zip_sha256 != expected_sha256:
            raise ValueError(f"{ZIP_NAME} differs from exported ZIP")
        # Read the central directory and members from the same open file we hashed.
        try:
            with zipfile.ZipFile(stream) as archive:
                entries = archive.infolist()
                if len(entries) != len(expected):
                    raise ValueError("ZIP entry count differs from inventory")
                seen = set()
                for entry in entries:
                    name = entry.orig_filename
                    if name != entry.filename or not _valid_name(name):
                        raise ValueError("unsafe ZIP entry name")
                    key = name.lower()
                    row = expected.get(key)
                    if key in seen or row is None or name != row[0]:
                        raise ValueError("unexpected, duplicate or incorrectly cased ZIP entry")
                    seen.add(key)
                    if (stat.S_IFMT(entry.external_attr >> 16) not in (0, stat.S_IFREG)
                            or entry.external_attr & (stat.FILE_ATTRIBUTE_DIRECTORY
                                                      | stat.FILE_ATTRIBUTE_REPARSE_POINT)):
                        raise ValueError(f"ZIP entry is not a regular file: {name}")
                    # Match the packager's format; reject encryption and patched data.
                    if (entry.compress_type not in (zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED)
                            or entry.flag_bits & (1 | 32 | 64)):
                        raise ValueError(f"unsupported ZIP entry format: {name}")
                    if entry.file_size != row[2]:
                        raise ValueError(f"ZIP entry size differs from inventory: {name}")
                destination.mkdir()  # Refuse to reuse an existing path.
                for entry in entries:
                    name, sha256, size = expected[entry.filename.lower()]
                    # Never give archive paths or metadata to a filesystem extractor.
                    with archive.open(entry) as member, (destination / name).open("xb") as target:
                        if _hash_stream(member, f"ZIP entry {name}", size, target) != sha256:
                            raise ValueError(f"ZIP entry SHA-256 differs from inventory: {name}")
        except (zipfile.BadZipFile, EOFError, UnicodeError, zlib.error) as exc:
            raise ValueError("invalid portable ZIP data") from exc
    return {"zip_sha256": zip_sha256, "zip_bytes": zip_bytes, "inventory_sha256": inventory_digest}


def windows_version():
    if sys.platform != "win32":
        raise ValueError("GUI startup requires Windows")
    major, minor, build = sys.getwindowsversion().platform_version
    return {"version": f"{major}.{minor}", "build": build}


class WindowError(ValueError):
    """An observation failure with a diagnostic authored by this script."""

    def __init__(self, code, message):
        super().__init__(message)
        self.code = code


def window_probe():
    """Build a Win32 probe for top-level HWNDs shown on a monitor by a PID."""
    import ctypes as ct
    from ctypes import wintypes as wt

    user32, dwmapi = ct.windll.user32, ct.windll.dwmapi
    callback = ct.WINFUNCTYPE(wt.BOOL, wt.HWND, wt.LPARAM)
    user32.EnumWindows.argtypes = (callback, wt.LPARAM)
    user32.EnumWindows.restype = wt.BOOL
    user32.GetWindowThreadProcessId.argtypes = (wt.HWND, ct.POINTER(wt.DWORD))
    user32.GetWindowThreadProcessId.restype = wt.DWORD
    user32.IsWindowVisible.argtypes = user32.IsIconic.argtypes = (wt.HWND,)
    user32.IsWindowVisible.restype = user32.IsIconic.restype = wt.BOOL
    user32.MonitorFromWindow.argtypes = (wt.HWND, wt.DWORD)
    user32.MonitorFromWindow.restype = wt.HMONITOR
    dwmapi.DwmGetWindowAttribute.argtypes = (wt.HWND, wt.DWORD, ct.c_void_p, wt.DWORD)
    dwmapi.DwmGetWindowAttribute.restype = ct.c_long

    def visible_windows(pid):
        windows = set()

        @callback
        def inspect(hwnd, _):
            owner = wt.DWORD()
            if (user32.GetWindowThreadProcessId(hwnd, ct.byref(owner)) and owner.value == pid
                    and user32.IsWindowVisible(hwnd) and not user32.IsIconic(hwnd)
                    and user32.MonitorFromWindow(hwnd, 0)):  # MONITOR_DEFAULTTONULL
                cloaked = wt.DWORD()
                if dwmapi.DwmGetWindowAttribute(hwnd, 14, ct.byref(cloaked),  # DWMWA_CLOAKED
                                                ct.sizeof(cloaked)) == 0 and not cloaked.value:
                    windows.add(hwnd)
            return True

        if not user32.EnumWindows(inspect, 0):
            raise WindowError("window_enumeration_failed",
                              "could not enumerate top-level windows in the runner session")
        return windows

    return visible_windows


def wait_for_window(child, timeout, sustain):
    deadline = time.monotonic() + timeout
    try:
        visible_windows = window_probe()
    except OSError as exc:
        raise WindowError("window_api_unavailable",
                          "could not load Win32 window visibility APIs" + _os_error_detail(exc)) from None
    visible_since = {}
    while time.monotonic() < deadline:
        if child.poll() is not None:
            raise WindowError("early_exit", f"Iris exited ({child.returncode}) before completing GUI startup")
        windows = visible_windows(child.pid)
        now = time.monotonic()
        if now >= deadline:
            break
        visible_since = {hwnd: visible_since.get(hwnd, now) for hwnd in windows}
        if any(now - first >= sustain for first in visible_since.values()) and child.poll() is None:
            return
        time.sleep(min(0.25, deadline - now))
    raise WindowError("window_timeout", f"Iris did not sustain a visible, non-minimized window within {timeout}s")


def _os_error_info(error):
    winerror = getattr(error, "winerror", None)
    if isinstance(winerror, int) and not isinstance(winerror, bool):
        return {"kind": "win32", "code": winerror}
    code = getattr(error, "errno", None)
    if isinstance(code, int) and not isinstance(code, bool):
        return {"kind": "os", "code": code}
    return None


def _os_error_detail(error):
    info = _os_error_info(error)
    if info is None:
        return ""
    kind = "Win32 error" if info["kind"] == "win32" else "OS error"
    return f" ({kind} {info['code']})"


def _startup_phases():
    return {name: {"status": "not_run"} for name in STARTUP_PHASES}


FIXTURE_CLEANUP_RETRY_DELAYS = (0.25, 0.5, 1.0, 2.0)


def _cleanup_startup_fixture(fixture):
    """Retry transient Windows sharing violations, but never accept incomplete cleanup."""
    for attempt in range(len(FIXTURE_CLEANUP_RETRY_DELAYS) + 1):
        try:
            fixture.cleanup()
            return
        except OSError as exc:
            if (getattr(exc, "winerror", None) != 32
                    or attempt == len(FIXTURE_CLEANUP_RETRY_DELAYS)):
                raise
            time.sleep(FIXTURE_CLEANUP_RETRY_DELAYS[attempt])


def _phase_failure(code, message, error=None):
    failure = {"status": "fail", "code": code, "error": message + _os_error_detail(error)}
    info = _os_error_info(error)
    if info is not None:
        failure["os_error"] = info
    return failure


def launch_product(product_dir, timeout, sustain, *, kind):
    """Record each phase, reaping the child before removing its fixture."""
    phases = _startup_phases()
    fixture = None
    try:
        try:
            fixture = tempfile.TemporaryDirectory(prefix="iris-startup-")
            work = Path(fixture.name).absolute()
            sample = work / "fixture"
            sample.mkdir()
            (sample / "example.txt").write_text("Iris release startup fixture\n", encoding="utf-8")
            # Do not inherit runner credentials or application configuration.
            env = {key: os.environ[key] for key in ("SystemRoot", "WINDIR") if key in os.environ}
            for key, name in (("HOME", "home"), ("USERPROFILE", "home"), ("APPDATA", "roaming"),
                              ("LOCALAPPDATA", "local"), ("TEMP", "temp"), ("TMP", "temp")):
                directory = work / name
                directory.mkdir(exist_ok=True)
                env[key] = str(directory)
            executable = product_dir.absolute() / IRIS_NAME
        except (OSError, ValueError) as exc:
            phases["fixture_preparation"] = _phase_failure(
                "fixture_prepare_failed", "could not prepare the GUI startup fixture", exc)
            return phases
        phases["fixture_preparation"]["status"] = "pass"
        try:
            child = subprocess.Popen([executable, sample], executable=executable, cwd=sample, env=env,
                                     stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                     stderr=subprocess.DEVNULL)
        except (OSError, ValueError) as exc:
            phases["startup"] = _phase_failure("launch_failed", f"could not launch {kind} Iris.exe", exc)
            return phases
        try:
            wait_for_window(child, timeout, sustain)
        except WindowError as exc:
            phases["startup"] = _phase_failure(exc.code, str(exc))
        except (OSError, ValueError) as exc:
            phases["startup"] = _phase_failure("window_observation_failed", "could not observe GUI startup", exc)
        else:
            phases["startup"]["status"] = "pass"
        finally:
            try:
                try:
                    if child.poll() is None:
                        child.kill()
                finally:
                    child.wait(timeout=5)
            except (OSError, ValueError, subprocess.TimeoutExpired) as exc:
                phases["child_reap"] = _phase_failure(
                    "reap_failed", f"could not terminate and reap {kind} Iris.exe", exc)
            else:
                phases["child_reap"]["status"] = "pass"
    finally:
        if fixture is not None:
            try:
                _cleanup_startup_fixture(fixture)
            except (OSError, ValueError) as exc:
                phases["fixture_cleanup"] = _phase_failure(
                    "fixture_cleanup_failed", "could not remove the GUI startup fixture", exc)
            else:
                phases["fixture_cleanup"]["status"] = "pass"
    return phases


def write_record(path, record, *, compact=False):
    text = json.dumps(record, indent=None if compact else 2, sort_keys=True) + "\n"
    if path:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")
    return text


def payload_record(args):
    try:
        return verify_install(args.install_dir, args.inventory, args.result, args.setup)
    except OSError:
        return {"status": "fail", "error": "could not read installer or payload verification inputs"}
    except ValueError as exc:
        return {"status": "fail", "error": str(exc)[:512]}


def _new_startup_record(args, **fields):
    return {"status": "fail", "timeout_seconds": args.timeout_seconds, "sustain_seconds": args.visible_seconds,
            "phases": _startup_phases(), **fields}


def _startup_passed(phases):
    return (isinstance(phases, dict) and set(phases) == set(STARTUP_PHASES)
            and all(phases[name] == {"status": "pass"} for name in STARTUP_PHASES))


def _finish_startup_record(record):
    record["status"] = "fail"
    phases = record["phases"]
    errors = [phase["error"] for phase in phases.values() if phase["status"] == "fail"]
    if "error" in record:
        errors.append(record["error"])
    if errors:
        record["error"] = "; ".join(errors)
    elif _startup_passed(phases):
        record["status"] = "pass"
    else:
        record["error"] = "GUI startup did not complete all phases"
    return record


def startup_record(args):
    record = _new_startup_record(args)
    try:
        record["windows"] = windows_version()
        payload = payload_record(args)
        write_record(args.payload_output, payload)
        if payload["status"] != "pass":
            raise ValueError("installed payload verification failed: " + payload["error"])
        for key in ("installer_sha256", "inventory_sha256"):
            record[key] = payload[key]
        record["phases"] = launch_product(args.install_dir, args.timeout_seconds, args.visible_seconds,
                                          kind="installed")
    except OSError:
        record["error"] = "could not record installed payload verification evidence"
    except ValueError as exc:
        record["error"] = str(exc)
    return _finish_startup_record(record)


def portable_startup_record(args):
    record = _new_startup_record(args, schema=2)
    try:
        record["windows"] = windows_version()
        with tempfile.TemporaryDirectory(prefix="iris-portable-") as work:
            product = Path(work) / "Iris"
            record.update(extract_portable(args.zip, args.inventory, args.result, product))
            record["phases"] = launch_product(product, args.timeout_seconds, args.visible_seconds, kind="portable")
    except OSError:
        record["error"] = "could not read portable ZIP inputs or prepare/clean up the extraction"
    except ValueError as exc:
        record["error"] = str(exc)[:512]
    return _finish_startup_record(record)


def check_portable(zip_path, report_path):
    """Require successful startup evidence for the exact ZIP about to ship."""
    if zip_path.name != ZIP_NAME:
        raise ValueError(f"portable package is not {ZIP_NAME}")
    report, _ = _read_json(report_path, "portable startup evidence", MAX_RESULT_BYTES)
    windows = report.get("windows")
    timeout, sustain = report.get("timeout_seconds"), report.get("sustain_seconds")
    inventory = report.get("inventory_sha256")
    if (type(report.get("schema")) is not int or report["schema"] != 2
            or report.get("status") != "pass" or "error" in report
            or not _startup_passed(report.get("phases"))
            or not isinstance(windows, dict) or not isinstance(windows.get("version"), str)
            or not re.fullmatch(r"[0-9]+\.[0-9]+", windows["version"])
            or type(windows.get("build")) is not int or windows["build"] <= 0
            or type(timeout) is not int or type(sustain) is not int or not 0 < sustain < timeout <= 120
            or not isinstance(inventory, str) or not SHA256_RE.fullmatch(inventory)):
        raise ValueError("invalid or unsuccessful portable startup evidence")
    sha256, size = _hash_file(zip_path, "final portable ZIP", MAX_ZIP_BYTES)
    if report.get("zip_sha256") != sha256 or type(report.get("zip_bytes")) is not int or report["zip_bytes"] != size:
        raise ValueError(f"final {ZIP_NAME} does not match portable startup evidence")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    verify = commands.add_parser("verify", help="compare installed files with the exported inventory")
    startup = commands.add_parser("startup", help="verify the payload and observe its GUI on Windows")
    portable = commands.add_parser("portable-startup", help="verify, extract and launch the portable ZIP on Windows")
    check = commands.add_parser("portable-check", help="bind retained startup evidence to the final ZIP")
    for command in (portable, check):
        command.add_argument("--zip", required=True, type=Path)
    check.add_argument("--evidence", required=True, type=Path)
    for command in (verify, startup, portable):
        command.add_argument("--inventory", required=True, type=Path)
        command.add_argument("--result", required=True, type=Path)
        command.add_argument("--output", required=command is portable, type=Path)
    for command in (verify, startup):
        command.add_argument("--install-dir", required=True, type=Path)
        command.add_argument("--setup", required=True, type=Path)
    startup.add_argument("--payload-output", type=Path, help="also record the installed payload verification")
    for command in (startup, portable):
        command.add_argument("--timeout-seconds", type=int, default=45)
        command.add_argument("--visible-seconds", type=int, default=2)
    args = parser.parse_args(argv)
    if args.command == "portable-check":
        try:
            check_portable(args.zip, args.evidence)
        except OSError:
            parser.exit(1, "could not read final portable ZIP or startup evidence\n")
        except ValueError as exc:
            parser.exit(1, f"{exc}\n")
        return 0
    is_startup = args.command != "verify"
    if is_startup and not 0 < args.visible_seconds < args.timeout_seconds <= 120:
        parser.error("require 0 < visible seconds < timeout seconds <= 120")
    produce = {"verify": payload_record, "startup": startup_record, "portable-startup": portable_startup_record}
    record = produce[args.command](args)
    try:
        text = write_record(args.output, record, compact=is_startup)
    except OSError:
        print("could not write Windows smoke evidence", file=sys.stderr)
        return 1
    if record["status"] != "pass":
        phase = "GUI startup" if is_startup else "installed payload verification"
        print(f"{phase} failed: {record['error']}", file=sys.stderr)
        return 1
    print(text, end="")
    return 0


if __name__ == "__main__":
    sys.exit(main())
