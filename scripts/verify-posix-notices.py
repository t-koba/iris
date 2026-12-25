#!/usr/bin/env python3
"""Verify final POSIX package notices against the target-generated manifest."""
import argparse
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import sys
import tarfile
import zipfile

ROOT = Path(__file__).resolve().parents[1]
POLICY_PATH = ROOT / "scripts/release-policy.json"
TARGETS = {"linux": "x86_64-unknown-linux-gnu", "macos": "aarch64-apple-darwin"}
DIRECTORY_SUFFIX = {
    "linux": "usr/share/doc/iris/THIRD-PARTY-NOTICES.txt",
    "macos": "Contents/Resources/THIRD-PARTY-NOTICES.txt",
}
CHUNK = 1 << 20


def require(ok, message):
    if not ok:
        raise ValueError(message)


def sha256_stream(stream):
    digest = hashlib.sha256()
    size = 0
    for chunk in iter(lambda: stream.read(CHUNK), b""):
        size += len(chunk)
        digest.update(chunk)
    return digest.hexdigest(), size


def member_name(name):
    require(isinstance(name, str) and name and "\x00" not in name, "invalid archive member")
    parts = name.lstrip("/").split("/")
    while parts and parts[0] == ".":
        parts.pop(0)
    require(parts and all(part not in ("", "..") for part in parts),
            "unsafe archive member: " + str(name))
    return "/".join(parts)


def load_manifest(path, platform):
    try:
        manifest = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as error:
        raise ValueError("third-party notice manifest is unavailable or invalid") from error
    policy = json.loads(POLICY_PATH.read_text(encoding="utf-8"))
    expected_path = policy["required_notice_paths"][platform]
    require(isinstance(manifest, dict) and manifest.get("schema") == 1,
            "invalid third-party notice manifest schema")
    require(manifest.get("target") == TARGETS[platform],
            "third-party notice manifest target differs from package platform")
    require(manifest.get("artifact_path") == expected_path,
            "third-party notice manifest path differs from release policy")
    digest, size = manifest.get("artifact_sha256"), manifest.get("artifact_bytes")
    require(isinstance(digest, str) and len(digest) == 64
            and all(char in "0123456789abcdef" for char in digest)
            and type(size) is int and size > 0,
            "invalid third-party notice manifest artifact binding")
    return expected_path, digest, size


def matches(relative, expected):
    return relative == expected or relative.endswith("/" + expected)


def scan_directory(payload, expected):
    require(payload.is_dir() and not payload.is_symlink(),
            "payload root is not a directory: " + str(payload))
    found = []
    root = payload.resolve()
    for base, dirs, files in os.walk(root):
        dirs[:] = sorted(name for name in dirs if not (Path(base) / name).is_symlink())
        for filename in sorted(files):
            if filename != PurePosixPath(expected).name:
                continue
            path = Path(base) / filename
            if path.is_symlink() or not path.is_file():
                continue
            relative = path.relative_to(root).as_posix()
            if not matches(relative, expected):
                continue
            with path.open("rb") as stream:
                found.append((relative, *sha256_stream(stream)))
    return found


def scan_tar(payload, expected):
    found = []
    with tarfile.open(payload, "r:gz") as archive:
        for member in archive:
            if not member.isfile():
                continue
            relative = member_name(member.name)
            if not matches(relative, expected):
                continue
            stream = archive.extractfile(member)
            require(stream is not None, "unreadable archive member: " + relative)
            with stream:
                found.append((relative, *sha256_stream(stream)))
    return found


def scan_zip(payload, expected):
    found = []
    with zipfile.ZipFile(payload) as archive:
        for info in archive.infolist():
            mode = (info.external_attr >> 16) & 0o170000
            if info.is_dir() or mode == 0o120000:
                continue
            relative = member_name(info.filename)
            if not matches(relative, expected):
                continue
            with archive.open(info) as stream:
                found.append((relative, *sha256_stream(stream)))
    return found


def verify(payload, platform, manifest_path):
    expected, digest, size = load_manifest(manifest_path, platform)
    if payload.is_dir():
        found = scan_directory(payload, DIRECTORY_SUFFIX[platform])
    elif payload.name.endswith((".tar.gz", ".tgz")):
        found = scan_tar(payload, expected)
    elif payload.name.endswith(".zip"):
        found = scan_zip(payload, expected)
    else:
        raise ValueError("unsupported payload (expected directory, tar.gz or zip): " + str(payload))
    require(len(found) == 1, platform + " payload must contain exactly one target-generated notice file")
    relative, actual, actual_size = found[0]
    require(actual == digest and actual_size == size,
            platform + " payload notice differs from generated manifest: " + relative)
    return actual_size


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("payload", type=Path, help="payload tree, tar.gz or zip")
    parser.add_argument("--platform", choices=sorted(TARGETS), required=True)
    parser.add_argument("--manifest", type=Path, required=True)
    args = parser.parse_args(argv)
    try:
        size = verify(args.payload, args.platform, args.manifest)
    except (ValueError, OSError, tarfile.TarError, zipfile.BadZipFile) as error:
        print("notice verification failed: " + str(error), file=sys.stderr)
        return 1
    print(f"verified {size} bytes of target-generated notices in {args.platform} payload")
    return 0


if __name__ == "__main__":
    sys.exit(main())
