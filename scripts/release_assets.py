#!/usr/bin/env python3
"""Verify the flat staged release inventory and its canonical SHA-256 sidecars."""
import argparse
import hashlib
from pathlib import Path
import re
import stat


def verify(directory: Path, version: str, deb_arch: str) -> None:
    # Only filename-safe characters from Cargo versions and Debian architectures.
    if not re.fullmatch(r"[0-9][0-9A-Za-z.+-]*", version):
        raise ValueError("invalid release version")
    if not re.fullmatch(r"[a-z0-9][a-z0-9-]*", deb_arch):
        raise ValueError("invalid Debian architecture")
    # The longest emitted name is one filesystem component; keep derived sidecar reads bounded.
    deb_name_length = len("iris_.deb.sha256") + len(version) + 1 + len(deb_arch)
    if deb_name_length > 255:
        raise ValueError("release asset filename exceeds the filesystem component limit")

    payloads = (
        "Iris-macos.zip",
        "Iris-macos.pkg",
        "Iris-linux-appdir.tar.gz",
        f"iris_{version}_{deb_arch}.deb",
        "Iris-windows.zip",
        "Iris-windows-setup.exe",
    )
    expected = set(payloads) | {f"{name}.sha256" for name in payloads}
    if not stat.S_ISDIR(directory.lstat().st_mode):
        raise ValueError("release asset directory must be a real directory")
    actual = {path.name for path in directory.iterdir()}
    if actual != expected:
        raise ValueError(f"inventory mismatch: missing {sorted(expected - actual)!r}, "
                         f"extra {sorted(actual - expected)!r}")

    for name in sorted(expected):
        info = (directory / name).lstat()
        if not stat.S_ISREG(info.st_mode):
            raise ValueError(f"{name}: not a regular file")
        if not info.st_size:
            raise ValueError(f"{name}: empty release file")

    for name in payloads:
        sidecar = f"{name}.sha256"
        suffix = f"  {name}\n".encode("ascii")
        length = 64 + len(suffix)  # SHA-256 hex digest plus the exact filename suffix.
        with (directory / sidecar).open("rb") as stream:
            checksum = stream.read(length + 1)  # One extra byte detects oversize input.
        if len(checksum) != length or not checksum.endswith(suffix):
            raise ValueError(f"{sidecar}: expected a single checksum for {name}")
        with (directory / name).open("rb") as stream:
            digest = hashlib.file_digest(stream, "sha256").hexdigest().encode("ascii")
        if checksum != digest + suffix:
            raise ValueError(f"{sidecar}: SHA-256 digest mismatch for {name}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--version", required=True)
    parser.add_argument("--deb-arch", required=True)
    args = parser.parse_args()
    try:
        verify(args.directory, args.version, args.deb_arch)
    except (OSError, ValueError) as exc:
        parser.exit(1, f"release assets: {exc}\n")


if __name__ == "__main__":
    main()
