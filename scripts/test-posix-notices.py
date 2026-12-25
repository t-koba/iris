#!/usr/bin/env python3
"""Synthetic contracts for exact generated notice bytes in POSIX packages."""
import hashlib
import importlib.util
import json
from pathlib import Path
import sys
import tarfile
import tempfile
import unittest
import zipfile

ROOT = Path(__file__).resolve().parents[1]
sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location("posix_notice_verifier", ROOT / "scripts/verify-posix-notices.py")
verifier = importlib.util.module_from_spec(spec)
spec.loader.exec_module(verifier)


class PosixNoticeTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.data = b"synthetic target notice bytes\n"
        self.digest = hashlib.sha256(self.data).hexdigest()

    def manifest(self, platform="linux", **overrides):
        policy = json.loads((ROOT / "scripts/release-policy.json").read_text(encoding="utf-8"))
        target = verifier.TARGETS[platform]
        value = {
            "schema": 1,
            "target": target,
            "artifact_path": policy["required_notice_paths"][platform],
            "artifact_sha256": self.digest,
            "artifact_bytes": len(self.data),
        }
        value.update(overrides)
        path = self.root / f"{platform}-manifest.json"
        path.write_text(json.dumps(value), encoding="utf-8")
        return path, value

    def write_directory(self, platform, prefix="payload"):
        path = self.root / prefix
        relative = verifier.DIRECTORY_SUFFIX[platform]
        if platform == "macos" and prefix == "Iris.app":
            path = self.root / "Iris.app"
        target = path.joinpath(*Path(relative).parts)
        target.parent.mkdir(parents=True)
        target.write_bytes(self.data)
        return path

    def test_linux_directory_and_tarball(self):
        manifest, _ = self.manifest("linux")
        directory = self.write_directory("linux")
        self.assertEqual(verifier.verify(directory, "linux", manifest), len(self.data))
        archive = self.root / "appdir.tar.gz"
        relative = "Iris.AppDir/usr/share/doc/iris/THIRD-PARTY-NOTICES.txt"
        with tarfile.open(archive, "w:gz") as output:
            import io
            info = tarfile.TarInfo(relative)
            info.size = len(self.data)
            output.addfile(info, io.BytesIO(self.data))
        self.assertEqual(verifier.verify(archive, "linux", manifest), len(self.data))

    def test_macos_app_zip_and_expanded_pkg_directory(self):
        manifest, _ = self.manifest("macos")
        directory = self.write_directory("macos", "Iris.app")
        self.assertEqual(verifier.verify(directory, "macos", manifest), len(self.data))
        archive = self.root / "Iris-macos.zip"
        relative = "Iris.app/Contents/Resources/THIRD-PARTY-NOTICES.txt"
        with zipfile.ZipFile(archive, "w") as output:
            output.writestr(relative, self.data)
        self.assertEqual(verifier.verify(archive, "macos", manifest), len(self.data))
        expanded = self.write_directory("macos", "expanded-pkg/Payload/Applications/Iris.app")
        self.assertEqual(verifier.verify(expanded, "macos", manifest), len(self.data))

    def test_missing_tampered_or_duplicate_notice_fails(self):
        manifest, _ = self.manifest("linux")
        directory = self.root / "empty"
        directory.mkdir()
        with self.assertRaisesRegex(ValueError, "exactly one"):
            verifier.verify(directory, "linux", manifest)
        valid = self.write_directory("linux", "valid")
        path = valid / "usr/share/doc/iris/THIRD-PARTY-NOTICES.txt"
        path.write_bytes(b"tampered")
        with self.assertRaisesRegex(ValueError, "differs from generated manifest"):
            verifier.verify(valid, "linux", manifest)
        path.write_bytes(self.data)
        duplicate = valid / "nested/usr/share/doc/iris/THIRD-PARTY-NOTICES.txt"
        duplicate.parent.mkdir(parents=True)
        duplicate.write_bytes(self.data)
        with self.assertRaisesRegex(ValueError, "exactly one"):
            verifier.verify(valid, "linux", manifest)

    def test_manifest_target_path_digest_and_size_are_bound(self):
        payload = self.write_directory("linux")
        for overrides, expected in (
            ({"target": "aarch64-apple-darwin"}, "target differs"),
            ({"artifact_path": "../outside.txt"}, "path differs"),
            ({"artifact_sha256": "0" * 64}, "differs from generated"),
            ({"artifact_bytes": 0}, "invalid third-party notice manifest artifact binding"),
        ):
            manifest, _ = self.manifest("linux", **overrides)
            with self.subTest(overrides=overrides), self.assertRaisesRegex(ValueError, expected):
                verifier.verify(payload, "linux", manifest)

    def test_archive_path_traversal_is_rejected(self):
        with self.assertRaisesRegex(ValueError, "unsafe archive member"):
            verifier.member_name("Iris.AppDir/usr/../outside.txt")


if __name__ == "__main__":
    unittest.main()
