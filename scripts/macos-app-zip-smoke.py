#!/usr/bin/env python3
"""Verify or rehearse startup of the exact final macOS app ZIP."""
import argparse
from contextlib import suppress
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import signal
import stat
import struct
import subprocess
import sys
import tempfile
import time
import unicodedata
import zipfile
import zlib

ARTIFACT = "Iris-macos.zip"
APP = "Iris.app"
EXECUTABLE = f"{APP}/Contents/MacOS/Iris"


class VerificationError(ValueError):
    """A verification failure with a fixed, path-free diagnostic."""


def require(condition, message):
    if not condition:
        raise VerificationError(message)


def macho_executable(stream, size):
    # Check the Mach-O executable header, then consume its whole ZIP member so
    # ZipExtFile validates the declared size and CRC before ditto sees it.
    header = stream.read(32)
    magic = header[:4]
    valid = False
    if magic in (b"\xce\xfa\xed\xfe", b"\xcf\xfa\xed\xfe", b"\xfe\xed\xfa\xce", b"\xfe\xed\xfa\xcf"):
        endian = "<" if magic[0] in (0xCE, 0xCF) else ">"
        header_size = 32 if 0xCF in magic else 28
        if len(header) >= header_size:
            filetype, count, command_bytes = struct.unpack_from(endian + "III", header, 12)
            valid = filetype == 2 and count > 0 and count * 8 <= command_bytes <= size - header_size
    elif magic in (b"\xca\xfe\xba\xbe", b"\xca\xfe\xba\xbf"):
        # Universal binaries have a table of 32- or 64-bit slice descriptors.
        fat64 = magic[-1] == 0xBF
        if len(header) >= (32 if fat64 else 28):
            count = struct.unpack_from(">I", header, 4)[0]
            offset, length = struct.unpack_from(">QQ" if fat64 else ">II", header, 16)
            table_end = 8 + count * (32 if fat64 else 20)
            valid = count > 0 and table_end <= offset and length >= 28 and offset + length <= size
    total = len(header)
    while chunk := stream.read(1024 * 1024):
        total += len(chunk)
    return valid and total == size


def inspect_extra(data):
    # These extra records can supply an alternate path or Unix link metadata.
    while data:
        field, length = struct.unpack_from("<HH", data)
        require(field not in (0x7075, 0x000D, 0x756E) and 4 + length <= len(data),
                "unsafe ZIP extra field")
        data = data[4 + length:]


def inspect_zip(source):
    with zipfile.ZipFile(source) as archive:
        entries = set()
        nodes = {}
        found_executable = False
        for member in archive.infolist():
            name = member.orig_filename
            directory = name.endswith("/")
            parts = tuple((name[:-1] if directory else name).split("/"))
            require(name == member.filename and name.isprintable() and "\\" not in name
                    and ":" not in name and not any(part in ("", ".", "..") for part in parts)
                    and parts[0] in (APP, "__MACOSX") and (len(parts) > 1 or directory),
                    "unsafe ZIP member path")
            kind = stat.S_IFMT(member.external_attr >> 16)
            require(kind in (0, stat.S_IFDIR if directory else stat.S_IFREG)
                    and (directory or not member.external_attr & 0x10),
                    "ZIP member is not a regular file or directory")
            require(parts not in entries, "duplicate ZIP member path")
            entries.add(parts)
            for depth in range(1, len(parts) + 1):
                prefix = parts[:depth]
                key = unicodedata.normalize("NFC", "/".join(prefix).casefold())
                node = (prefix, directory or depth < len(parts))
                require(nodes.setdefault(key, node) == node, "conflicting ZIP member paths")
            inspect_extra(member.extra)
            require(member.compress_type in (zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED),
                    "unsupported ZIP compression")
            # Opening also checks that the local header agrees with the ZIP index
            # on the filename before another extractor gets to see the archive.
            with archive.open(member) as stream:
                if name == EXECUTABLE:
                    require(macho_executable(stream, member.file_size),
                            "ZIP executable is empty or not a Mach-O executable")
                    found_executable = True
            # Local extra fields are not exposed by ZipInfo. Read the lengths
            # of the filename and extra field at the end of the local header.
            source.seek(member.header_offset + 26)
            name_length, extra_length = struct.unpack("<HH", source.read(4))
            source.seek(name_length, os.SEEK_CUR)
            inspect_extra(source.read(extra_length))
        require(found_executable, "ZIP executable is missing")


def run_tool(command, *args, capture=False, cwd=None, env=None, timeout=None, allowed=(0,)):
    if timeout is None:
        timeout = int(os.environ.get("IRIS_RELEASE_AUDIT_COMMAND_SECONDS", "30"))
    result = subprocess.run([str(command), *map(str, args)], stdin=subprocess.DEVNULL,
                            stdout=subprocess.PIPE if capture else subprocess.DEVNULL,
                            stderr=subprocess.STDOUT, check=False,
                            cwd=cwd, env={**os.environ, "LC_ALL": "C"} if env is None else env,
                            timeout=timeout)
    require(result.returncode in allowed, f"{Path(command).name} failed")
    return result


def inspect_extracted(root, mode):
    executable = root / EXECUTABLE
    for parent in (root / APP, executable.parent.parent, executable.parent):
        require(stat.S_ISDIR(parent.lstat().st_mode), "extracted bundle path is not a directory")
    file_stat = executable.lstat()
    require(stat.S_ISREG(file_stat.st_mode) and os.access(executable, os.X_OK),
            "extracted Iris is not a regular executable")
    with executable.open("rb") as stream:
        require(macho_executable(stream, file_stat.st_size), "extracted Iris is not a Mach-O executable")
    app = root / APP
    run_tool("/usr/bin/codesign", "--verify", "--deep", "--strict", app)
    if mode == "signed":
        details = run_tool("/usr/bin/codesign", "--display", "--verbose=4", app, capture=True).stdout
        require(any(line.startswith(b"Authority=Developer ID Application: ") for line in details.splitlines()),
                "extracted app lacks Developer ID Application authority")
        assessment = run_tool("/usr/sbin/spctl", "--assess", "--type", "execute", "--verbose=2", app, capture=True).stdout
        require(any(line.endswith(b": accepted") for line in assessment.splitlines()),
                "extracted app was not accepted by spctl")
        run_tool("/usr/bin/xcrun", "stapler", "validate", app)


def sustain_window(binary, probe, sample, work, env, seconds):
    # Launch the validated executable itself, not LaunchServices or the staged app.
    try:
        child = subprocess.Popen([binary, sample], cwd=work, env=env, stdin=subprocess.DEVNULL,
                                 stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                 start_new_session=True)
    except OSError:
        raise VerificationError("could not launch extracted Iris executable") from None
    try:
        deadline = time.monotonic() + seconds
        visible = False
        while (remaining := deadline - time.monotonic()) > 0:
            require(child.poll() is None, "Iris exited before completing GUI startup")
            try:
                code = run_tool(probe, child.pid, cwd=work, env=env,
                                timeout=min(3, remaining), allowed=(0, 1, 2)).returncode
            except subprocess.TimeoutExpired:
                raise VerificationError("WindowServer visibility probe timed out") from None
            require(code != 2, "WindowServer window list unavailable in the runner session")
            if code == 0 and visible and time.monotonic() < deadline and child.poll() is None:
                return
            visible = code == 0
            time.sleep(min(1, max(0, deadline - time.monotonic())))
        raise VerificationError(f"Iris did not sustain an on-screen window within {seconds}s")
    finally:
        with suppress(ProcessLookupError):
            os.killpg(child.pid, signal.SIGTERM)
        try:
            child.wait(timeout=2)
        except subprocess.TimeoutExpired:
            pass
        finally:
            # Stop any remaining members of the private group, even if Iris exited.
            with suppress(ProcessLookupError):
                os.killpg(child.pid, signal.SIGKILL)
            child.wait(timeout=3)


def startup(binary, work, seconds):
    home, tmp, sample = (work / name for name in ("home", "tmp", "sample"))
    for directory in (home, tmp, sample):
        directory.mkdir()
    (sample / "sample.txt").write_text("Iris ZIP startup rehearsal\n", encoding="utf-8")
    env = {"PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "LANG": "en_US.UTF-8",
           "HOME": str(home), "TMPDIR": str(tmp) + "/"}
    runner = {}
    for key, option, pattern in (("macos_version", "-productVersion", rb"[0-9]{1,3}(?:\.[0-9]{1,3}){1,2}"),
                                 ("macos_build", "-buildVersion", rb"[0-9]{1,3}[A-Z][0-9]{1,8}[a-z]?")):
        value = run_tool("/usr/bin/sw_vers", option, capture=True, cwd=work, env=env).stdout.strip()
        require(re.fullmatch(pattern, value), "unexpected macOS version or build")
        runner[key] = value.decode("ascii")
    probe = work / "window-probe"
    source = Path(__file__).with_name("macos-installer-window.swift").resolve()
    run_tool("/usr/bin/xcrun", "swiftc", "-module-cache-path", work / "swift-cache",
             source, "-o", probe, cwd=work, env=env)
    sustain_window(binary, probe, sample, work, env, seconds)
    return {**runner, "startup": "observed sustained on-screen Iris window"}


def zip_record(source, mode):
    info = os.fstat(source.fileno())
    require(stat.S_ISREG(info.st_mode) and info.st_size > 0, "ZIP is empty or not a regular file")
    source.seek(0)
    digest = hashlib.sha256()
    for chunk in iter(lambda: source.read(1024 * 1024), b""):
        digest.update(chunk)
    record = {"schema": 1, "artifact": ARTIFACT, "mode": mode, "bytes": info.st_size,
              "sha256": digest.hexdigest(), "codesign": True}
    if mode == "signed":
        record.update(developer_id=True, spctl=True, stapler=True)
    return record


def evidence_bytes(record):
    return (json.dumps(record, sort_keys=True, separators=(",", ":")) + "\n").encode("utf-8")


def fingerprint(info):
    return info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns


def check_checksum(zip_path, digest):
    checksum = zip_path.with_name(ARTIFACT + ".sha256")
    require(not checksum.is_symlink() and checksum.is_file(), "missing adjacent ZIP checksum")
    expected = f"{digest}  {ARTIFACT}\n".encode("ascii")
    with checksum.open("rb") as stream:
        require(stream.read(len(expected) + 1) == expected,
                "ZIP SHA-256 differs from the adjacent release checksum")


def verify(zip_path, mode, output, *, startup_seconds=None):
    # Never leave a previous success report behind on failure.
    output.unlink(missing_ok=True)
    require(sys.platform == "darwin", "verification requires macOS")
    zip_path = zip_path.absolute()
    with tempfile.TemporaryDirectory(prefix="iris-zip-") as directory:
        work = Path(directory)
        candidate = zip_path
        if startup_seconds is not None:
            require(not zip_path.is_symlink() and zip_path.is_file(), "expected a regular macOS ZIP")
            # The checksum, ZIP preflight and ditto must operate on the same bytes.
            # Extract a private snapshot, not a pathname that can be replaced after preflight.
            candidate = work / ARTIFACT
            shutil.copyfile(zip_path, candidate)
        with candidate.open("rb") as source:
            before = fingerprint(os.fstat(source.fileno()))
            record = zip_record(source, mode)
            if startup_seconds is not None:
                check_checksum(zip_path, record["sha256"])
            inspect_zip(source)
            root = work / "bundle"
            root.mkdir()
            run_tool("/usr/bin/ditto", "-x", "-k", candidate, root)
            inspect_extracted(root, mode)
            require(before == fingerprint(candidate.stat()) == fingerprint(os.fstat(source.fileno())),
                    "ZIP changed during verification")
            if startup_seconds is not None:
                record.update(checksum=True, **startup(root / EXECUTABLE, work, startup_seconds))
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_bytes(evidence_bytes(record))


def check(zip_path, mode, evidence):
    with zip_path.open("rb") as source:
        expected = evidence_bytes(zip_record(source, mode))
    # Only accept the canonical record this verifier writes. The read is bounded;
    # additional fields, duplicate keys, changed types and trailing bytes all fail.
    with evidence.open("rb") as stream:
        require(stream.read(len(expected) + 1) == expected,
                "evidence does not match the downloaded ZIP or requested mode")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    for name, argument in (("verify", "--output"), ("startup", "--output"), ("check", "--evidence")):
        command = commands.add_parser(name)
        command.add_argument("--zip", type=Path, required=True)
        command.add_argument("--mode", choices=("unsigned", "signed"), required=True)
        command.add_argument(argument, type=Path, required=True)
        if name == "startup":
            command.add_argument("--startup-seconds", type=int, default=30)
    args = parser.parse_args()
    try:
        require(args.zip.name == ARTIFACT, "unexpected macOS ZIP artifact name")
        if args.command == "check":
            check(args.zip, args.mode, args.evidence)
        else:
            seconds = getattr(args, "startup_seconds", None)
            if seconds is not None and seconds <= 0:
                parser.error("--startup-seconds must be positive")
            verify(args.zip, args.mode, args.output, startup_seconds=seconds)
    except VerificationError as error:
        print(f"macOS ZIP verification failed: {error}", file=sys.stderr)
        return 1
    except (OSError, ValueError, zipfile.BadZipFile, struct.error, zlib.error,
            RuntimeError, subprocess.TimeoutExpired):
        print("macOS ZIP verification failed: could not read, extract, assess or write evidence", file=sys.stderr)
        return 1
    print("macOS ZIP evidence " + ("matched" if args.command == "check" else "written"))
    return 0


if __name__ == "__main__":
    sys.exit(main())
