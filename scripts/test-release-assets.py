#!/usr/bin/env python3
"""Offline tests for the assembled release inventory and checksum contract."""
import hashlib
from pathlib import Path
import re
from tempfile import TemporaryDirectory
import unittest

from release_assets import verify

ROOT = Path(__file__).resolve().parents[1]
VERSION = "1.2.3-rc.1+build"
ARCH = "amd64"
PAYLOADS = (
    "Iris-macos.zip",
    "Iris-macos.pkg",
    "Iris-linux-appdir.tar.gz",
    "iris_1.2.3-rc.1+build_amd64.deb",
    "Iris-windows.zip",
    "Iris-windows-setup.exe",
)


class ReleaseAssets(unittest.TestCase):
    def setUp(self):
        self.directory = Path(self.enterContext(TemporaryDirectory()))
        for name in PAYLOADS:
            content = f"test payload: {name}\n".encode("ascii")
            (self.directory / name).write_bytes(content)
            digest = hashlib.sha256(content).hexdigest()
            (self.directory / f"{name}.sha256").write_bytes(f"{digest}  {name}\n".encode("ascii"))
        self.payload = self.directory / PAYLOADS[0]
        self.sidecar = self.directory / f"{PAYLOADS[0]}.sha256"

    def test_valid_inventory(self):
        verify(self.directory, VERSION, ARCH)

    def test_sidecar_copied_from_another_valid_asset(self):
        # sha256sum -c would verify the intact macOS PKG named in this record,
        # without noticing that the ZIP's digest was never checked.
        self.sidecar.write_bytes((self.directory / "Iris-macos.pkg.sha256").read_bytes())
        with self.assertRaisesRegex(ValueError, r"Iris-macos\.zip\.sha256: expected a single checksum"):
            verify(self.directory, VERSION, ARCH)

    def test_tampered_digest_or_name(self):
        line = self.sidecar.read_bytes()
        wrong_first_digit = b"1" if line.startswith(b"0") else b"0"
        for content, error in (
            (wrong_first_digit + line[1:], "digest mismatch"),
            (line.replace(b"Iris-", b"iris-"), "expected a single checksum"),
        ):
            with self.subTest(error=error):
                self.sidecar.write_bytes(content)
                with self.assertRaisesRegex(ValueError, error):
                    verify(self.directory, VERSION, ARCH)

    def test_sidecar_must_be_canonical(self):
        line = self.sidecar.read_bytes()
        for content in (
            line[:64].upper() + line[64:],
            line[:-1],
            line[:-1] + b"\r\n",
            line.replace(b"  ", b" *"),
            line * 2,
            line + b" " * 4096,
        ):
            with self.subTest(suffix=content[-32:]):
                self.sidecar.write_bytes(content)
                with self.assertRaises(ValueError):
                    verify(self.directory, VERSION, ARCH)

    def test_missing_or_extra_inventory(self):
        for path in (self.payload, self.sidecar):
            with self.subTest(missing=path.name):
                content = path.read_bytes()
                path.unlink()
                with self.assertRaisesRegex(ValueError, "inventory mismatch: missing"):
                    verify(self.directory, VERSION, ARCH)
                path.write_bytes(content)
        (self.directory / ".unexpected").touch()
        with self.assertRaisesRegex(ValueError, r"extra \['\.unexpected'\]"):
            verify(self.directory, VERSION, ARCH)

    def test_nonregular_inventory(self):
        target = self.directory / PAYLOADS[1]
        for path in (self.payload, self.sidecar):
            with self.subTest(nonregular=path.name):
                content = path.read_bytes()
                path.unlink()
                path.mkdir()
                with self.assertRaisesRegex(ValueError, "not a regular file"):
                    verify(self.directory, VERSION, ARCH)
                path.rmdir()
                path.symlink_to(target)
                with self.assertRaisesRegex(ValueError, "not a regular file"):
                    verify(self.directory, VERSION, ARCH)
                path.unlink()
                path.write_bytes(content)

    def test_empty_payload(self):
        self.payload.write_bytes(b"")
        self.sidecar.write_bytes(f"{hashlib.sha256(b'').hexdigest()}  {self.payload.name}\n".encode("ascii"))
        with self.assertRaisesRegex(ValueError, "empty release file"):
            verify(self.directory, VERSION, ARCH)

    def test_invalid_filename_components(self):
        for invalid in ("", "1/../../2", r"1\2", "1\n2", "1_2"):
            with self.subTest(invalid=invalid):
                with self.assertRaisesRegex(ValueError, "invalid release version"):
                    verify(self.directory, invalid, ARCH)
                with self.assertRaisesRegex(ValueError, "invalid Debian architecture"):
                    verify(self.directory, VERSION, invalid)
        with self.assertRaisesRegex(ValueError, "filesystem component limit"):
            verify(self.directory, "1" * 250, ARCH)

    def test_workflow_wiring(self):
        workflow = (ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")
        jobs = dict(re.findall(r"(?ms)^  ([\w-]+):\n(.*?)(?=^  \S|\Z)", workflow))
        self.assertIn("        run: python3 scripts/test-release-assets.py\n", jobs["release-preflight"])
        step = jobs["verify-release"].split("      - name: Verify complete release set\n", 1)[1]
        gate = step.split("\n      - ", 1)[0]
        self.assertIn('        run: >-\n'
                      '          python3 scripts/release_assets.py dist/release\n'
                      '          --version "$IRIS_RELEASE_VERSION" --deb-arch "$DEB_ARCH"', gate)
        self.assertIn('"$($hash.Hash.ToLowerInvariant())  $file`n" | '
                      'Out-File -Encoding ascii -NoNewline "$file.sha256"', jobs["package-windows"])


if __name__ == "__main__":
    unittest.main()
