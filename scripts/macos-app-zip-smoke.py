#!/usr/bin/env python3
"""Verify the final macOS app ZIP; bind its audit evidence to publication bytes."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import stat
import struct
import subprocess
import sys
import tempfile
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


def run_tool(command, *args, capture=False):
    result = subprocess.run([command, *map(str, args)], stdin=subprocess.DEVNULL,
                            stdout=subprocess.PIPE if capture else subprocess.DEVNULL,
                            stderr=subprocess.STDOUT, check=False,
                            env={**os.environ, "LC_ALL": "C"},
                            timeout=int(os.environ.get("IRIS_RELEASE_AUDIT_COMMAND_SECONDS", "30")))
    require(result.returncode == 0, f"{Path(command).name} failed")
    return result.stdout or b""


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
        details = run_tool("/usr/bin/codesign", "--display", "--verbose=4", app, capture=True)
        require(any(line.startswith(b"Authority=Developer ID Application: ") for line in details.splitlines()),
                "extracted app lacks Developer ID Application authority")
        assessment = run_tool("/usr/sbin/spctl", "--assess", "--type", "execute", "--verbose=2", app, capture=True)
        require(any(line.endswith(b": accepted") for line in assessment.splitlines()),
                "extracted app was not accepted by spctl")
        run_tool("/usr/bin/xcrun", "stapler", "validate", app)


def evidence_bytes(source, mode):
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
    return (json.dumps(record, sort_keys=True, separators=(",", ":")) + "\n").encode("utf-8")


def fingerprint(info):
    return info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns


def verify(zip_path, mode, output):
    require(sys.platform == "darwin", "verification requires macOS")
    # Never leave a previous success report behind on failure.
    output.unlink(missing_ok=True)
    zip_path = zip_path.absolute()
    with zip_path.open("rb") as source:
        before = fingerprint(os.fstat(source.fileno()))
        inspect_zip(source)
        with tempfile.TemporaryDirectory(prefix="iris-zip-") as directory:
            root = Path(directory)
            run_tool("/usr/bin/ditto", "-x", "-k", zip_path, root)
            inspect_extracted(root, mode)
        evidence = evidence_bytes(source, mode)
        require(before == fingerprint(zip_path.stat()) == fingerprint(os.fstat(source.fileno())),
                "ZIP changed during verification")
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_bytes(evidence)


def check(zip_path, mode, evidence):
    with zip_path.open("rb") as source:
        expected = evidence_bytes(source, mode)
    # Only accept the canonical record this verifier writes. The read is bounded;
    # additional fields, duplicate keys, changed types and trailing bytes all fail.
    with evidence.open("rb") as stream:
        require(stream.read(len(expected) + 1) == expected,
                "evidence does not match the downloaded ZIP or requested mode")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    for name, argument in (("verify", "--output"), ("check", "--evidence")):
        command = commands.add_parser(name)
        command.add_argument("--zip", type=Path, required=True)
        command.add_argument("--mode", choices=("unsigned", "signed"), required=True)
        command.add_argument(argument, type=Path, required=True)
    args = parser.parse_args()
    try:
        require(args.zip.name == ARTIFACT, "unexpected macOS ZIP artifact name")
        if args.command == "verify":
            verify(args.zip, args.mode, args.output)
        else:
            check(args.zip, args.mode, args.evidence)
    except VerificationError as error:
        print(f"macOS ZIP verification failed: {error}", file=sys.stderr)
        return 1
    except (OSError, ValueError, zipfile.BadZipFile, struct.error, zlib.error,
            RuntimeError, subprocess.TimeoutExpired):
        print("macOS ZIP verification failed: could not read, extract, assess or write evidence", file=sys.stderr)
        return 1
    print("macOS ZIP evidence " + ("written" if args.command == "verify" else "matched"))
    return 0


if __name__ == "__main__":
    sys.exit(main())
