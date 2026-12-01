#!/usr/bin/env python3
"""Synthetic ZIP and workflow contracts; never run real macOS tools."""
import hashlib
import importlib.util
import json
from pathlib import Path
import re
import stat
import struct
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch
import zlib
import warnings
import zipfile

SCRIPT = Path(__file__).with_name("macos-app-zip-smoke.py")
SPEC = importlib.util.spec_from_file_location("macos_app_zip_smoke", SCRIPT)
VERIFY = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(VERIFY)
ROOT = SCRIPT.resolve().parents[1]
EXECUTABLE = "Iris.app/Contents/MacOS/Iris"
# arm64 MH_EXECUTE header plus one LC_UUID (not meant to be launched or signed).
MACHO = struct.pack("<8I2I16s", 0xFEEDFACF, 0x0100000C, 0, 2, 1, 24, 0, 0, 0x1B, 24, b"fixture")


class Verification(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.archive = self.root / "stage/Iris-macos.zip"
        self.archive.parent.mkdir()
        self.report = self.root / "audit/report.json"
        self.enterContext(patch.object(VERIFY.sys, "platform", "darwin"))
        self.tool = self.enterContext(patch.object(VERIFY.subprocess, "run", side_effect=self.native))
        self.permissions = 0o755
        self.results = {}

    def write_zip(self, executable=MACHO, *others, compression=zipfile.ZIP_DEFLATED):
        with zipfile.ZipFile(self.archive, "w", compression) as bundle:
            bundle.writestr("Iris.app/", b"")
            bundle.writestr("__MACOSX/._Iris.app", b"synthetic AppleDouble metadata")
            if executable is not None:
                bundle.writestr(EXECUTABLE, executable)
            for path, data in others:
                bundle.writestr(path, data)

    def native(self, args, **kwargs):
        command = args[0]
        if command == "/usr/bin/ditto":
            self.assertEqual(args[1:-1], ["-x", "-k", str(self.archive)])
            self.extraction = Path(args[-1])
            executable = self.extraction / EXECUTABLE
            with zipfile.ZipFile(self.archive) as bundle:
                executable.parent.mkdir(parents=True)
                executable.write_bytes(bundle.read(EXECUTABLE))
                executable.chmod(self.permissions)
        else:
            self.assertEqual(Path(args[-1]), self.extraction / "Iris.app")
            self.assertTrue((self.extraction / EXECUTABLE).exists())
        key = (command, args[1])
        example_output = {
            ("/usr/bin/codesign", "--display"): b"Authority=Developer ID Application: Private Person (TEAM)\n",
            ("/usr/sbin/spctl", "--assess"): f"{args[-1]}: accepted\nsource=Notarized Developer ID\n".encode(),
        }
        code, text = self.results.get(key, (0, example_output.get(key, b"")))
        return subprocess.CompletedProcess(args, code, text)

    def verify(self, mode="unsigned"):
        VERIFY.verify(self.archive, mode, self.report)

    def test_rejects_missing_empty_and_malformed_executable_before_extracting(self):
        for data in (None, b"", b"not an executable", MACHO[:4], MACHO[:32],
                     MACHO[:12] + struct.pack("<I", 6) + MACHO[16:], b"\xca\xfe\xba\xbe" + b"\0" * 64):
            with self.subTest(data=data):
                self.write_zip(data)
                with self.assertRaisesRegex(VERIFY.VerificationError, "ZIP executable"):
                    self.verify()
                self.tool.assert_not_called()
                self.assertFalse(self.report.exists())

    def test_reads_the_full_executable_member_to_validate_its_crc(self):
        self.write_zip(compression=zipfile.ZIP_STORED)
        with zipfile.ZipFile(self.archive) as bundle:
            member = bundle.getinfo(EXECUTABLE)
            with self.archive.open("r+b") as archive:
                archive.seek(member.header_offset + 26)
                name_length, extra_length = struct.unpack("<HH", archive.read(4))
                data_offset = member.header_offset + 30 + name_length + extra_length
                archive.seek(data_offset + 40)
                original = archive.read(1)
                archive.seek(data_offset + 40)
                archive.write(bytes([original[0] ^ 1]))
        with self.assertRaises((zipfile.BadZipFile, zlib.error)):
            self.verify()
        self.tool.assert_not_called()

    def test_rejects_unsafe_and_ambiguous_paths_before_extracting(self):
        link = zipfile.ZipInfo("Iris.app/Contents/link")
        link.create_system = 3
        link.external_attr = (stat.S_IFLNK | 0o777) << 16
        for path in ("/Iris.app/Contents/file", "Iris.app/../../outside", "Iris.app/./file",
                     "Iris.app//file", "Iris.app/Contents\\file", "other/file",
                     EXECUTABLE, EXECUTABLE + "/file", "Iris.app/contents/file", "Iris.app/Contents/", link):
            with self.subTest(path=path), warnings.catch_warnings():
                warnings.filterwarnings("ignore", "Duplicate name:", UserWarning)
                # Use two directory entries in the duplicate-directory case.
                duplicate_dir = ((path, b""),) if path == "Iris.app/Contents/" else ()
                self.write_zip(MACHO, (path, b""), *duplicate_dir)
                with self.assertRaisesRegex(VERIFY.VerificationError, "ZIP member"):
                    self.verify()
                self.tool.assert_not_called()

    def test_rejects_local_alternate_path_metadata(self):
        entry = zipfile.ZipInfo("Iris.app/Contents/Resources/file")
        entry.extra = struct.pack("<HH", 0xCAFE, 0)
        self.write_zip(MACHO, (entry, b""))
        with zipfile.ZipFile(self.archive) as bundle:
            extra_offset = bundle.getinfo(entry.filename).header_offset + 30 + len(entry.filename)
        with self.archive.open("r+b") as archive:
            archive.seek(extra_offset)
            archive.write(struct.pack("<H", 0x7075))
        with self.assertRaisesRegex(VERIFY.VerificationError, "unsafe ZIP extra field"):
            self.verify()
        self.tool.assert_not_called()

    def test_requires_executable_permissions_after_extraction(self):
        self.write_zip()
        self.permissions = 0o644
        with self.assertRaisesRegex(VERIFY.VerificationError, "not a regular executable"):
            self.verify()
        self.assertEqual(self.tool.call_count, 1)
        self.assertFalse(self.extraction.exists())

    def test_both_modes_verify_the_extracted_bundle_and_write_path_free_evidence(self):
        self.write_zip()
        expected = [["/usr/bin/codesign", "--verify", "--deep", "--strict"]]
        signed = [["/usr/bin/codesign", "--display", "--verbose=4"],
                  ["/usr/sbin/spctl", "--assess", "--type", "execute", "--verbose=2"],
                  ["/usr/bin/xcrun", "stapler", "validate"]]
        content = self.archive.read_bytes()
        for mode in ("unsigned", "signed"):
            with self.subTest(mode=mode):
                self.tool.reset_mock()
                self.verify(mode)
                calls = [call.args[0][:-1] for call in self.tool.call_args_list[1:]]
                self.assertEqual(calls, expected + (signed if mode == "signed" else []))
                record = dict(schema=1, artifact="Iris-macos.zip", mode=mode, codesign=True,
                              bytes=len(content), sha256=hashlib.sha256(content).hexdigest())
                if mode == "signed":
                    record.update(developer_id=True, spctl=True, stapler=True)
                self.assertEqual(json.loads(self.report.read_text(encoding="utf-8")), record)
                self.assertFalse(self.extraction.exists())

    def test_verification_failures_cannot_leave_a_success_report(self):
        self.write_zip()
        self.report.parent.mkdir()
        for command, flag, result in (
            ("/usr/bin/codesign", "--verify", (1, b"")),
            ("/usr/bin/codesign", "--display", (0, b"Authority=Apple Development: Private Person\n")),
            ("/usr/sbin/spctl", "--assess", (0, b"Iris.app: rejected\n")),
            ("/usr/bin/xcrun", "stapler", (1, b"")),
        ):
            with self.subTest(command=command, flag=flag):
                self.report.write_text("stale success", encoding="utf-8")
                self.results = {(command, flag): result}
                with self.assertRaises(VERIFY.VerificationError):
                    self.verify("signed")
                self.assertFalse(self.report.exists())

    def test_check_binds_downloaded_zip_bytes_and_requested_mode(self):
        self.write_zip()
        self.verify("signed")
        content = self.archive.read_bytes()
        downloaded = self.root / "download/Iris-macos.zip"
        downloaded.parent.mkdir()
        downloaded.write_bytes(content)
        self.tool.reset_mock()
        VERIFY.check(downloaded, "signed", self.report)
        with self.assertRaisesRegex(VERIFY.VerificationError, "does not match"):
            VERIFY.check(downloaded, "unsigned", self.report)
        for changed in (content[:-1] + bytes([content[-1] ^ 1]), content + b"x"):
            downloaded.write_bytes(changed)
            with self.assertRaisesRegex(VERIFY.VerificationError, "does not match"):
                VERIFY.check(downloaded, "signed", self.report)
        downloaded.write_bytes(content)
        report = self.report.read_bytes()
        for changed in (report.replace(b'"stapler":true', b'"stapler":1'), report + b" " * 4096,
                        report.replace(b'"schema":1', b'"schema":1,"schema":1')):
            self.report.write_bytes(changed)
            with self.assertRaisesRegex(VERIFY.VerificationError, "does not match"):
                VERIFY.check(downloaded, "signed", self.report)
        self.tool.assert_not_called()


def job(workflow, name):
    return re.split(r"\n  [\w-]+:\n", workflow.split(f"\n  {name}:\n", 1)[1], maxsplit=1)[0]


def steps(job_text):
    return dict(block.split("\n", 1) for block in job_text.split("      - name: ")[1:])


class Workflow(unittest.TestCase):
    def test_zip_evidence_gates_upload_and_publication_in_both_modes(self):
        release = (ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")
        ci = (ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        package = steps(job(release, "package-macos"))
        publish = steps(job(release, "publish"))
        self.assertIn("package-macos", job(release, "publish").split("needs: ", 1)[1].splitlines()[0])
        verify = "Verify final macOS ZIP"
        check = "Gate publication on final macOS ZIP evidence"
        for workflow_steps, names in (
            (package, ("Package macOS app", verify, "Stage macOS release assets", "Retain macos audit evidence")),
            (publish, ("Download macOS audit evidence", "Download staged release assets", check,
                       "Publish complete release")),
        ):
            indices = [list(workflow_steps).index(name) for name in names]
            self.assertEqual(indices, sorted(indices))
        for step, command, artifact_dir, flag, evidence_dir in (
            (package[verify], "verify", "macos", "output", "audit"),
            (publish[check], "check", "release", "evidence", "audit/macos"),
        ):
            self.assertNotRegex(step, r"(?m)^        (?:if|continue-on-error):")
            self.assertIn("SIGNING_MODE: ${{ needs.release-preflight.outputs.signing_mode }}", step)
            self.assertIn(f"python3 scripts/macos-app-zip-smoke.py {command} --zip dist/{artifact_dir}/Iris-macos.zip", step)
            self.assertIn(f'--mode "$SIGNING_MODE" --{flag} {evidence_dir}/macos-app-zip-smoke.json', step)
        self.assertIn("name: audit-macos", package["Retain macos audit evidence"])
        self.assertIn("audit/macos-app-zip-smoke.json", package["Retain macos audit evidence"])
        self.assertIn("name: audit-macos", publish["Download macOS audit evidence"])
        self.assertIn("path: audit/macos", publish["Download macOS audit evidence"])
        self.assertIn("path: dist/release", publish["Download staged release assets"])
        for workflow, job_name in ((release, "release-preflight"), (ci, "workflow-contracts")):
            test_step = steps(job(workflow, job_name))["Validate macOS ZIP verification offline"]
            self.assertIn("run: python3 scripts/test-macos-app-zip-smoke.py", test_step)
            self.assertNotIn("if:", test_step)
        native_step = steps(job(ci, "test"))["Verify exact app ZIP with native macOS tools"]
        self.assertIn("if: matrix.os == 'macos-latest'", native_step)
        self.assertIn("run: python3 scripts/test-macos-app-zip-native.py", native_step)
        runtime = (ROOT / ".github/workflows/macos-runtime-validation.yml").read_text(encoding="utf-8")
        runtime_steps = steps(job(runtime, "validate"))
        pretag = runtime_steps["Audit pinned production package"]
        package_command = "./scripts/package-macos-app.sh"
        zip_command = "python3 scripts/macos-app-zip-smoke.py verify --zip dist/macos/Iris-macos.zip --mode unsigned --output audit/macos-app-zip-smoke.json"
        self.assertLess(pretag.index(package_command), pretag.index(zip_command))
        self.assertIn("audit/macos-app-zip-smoke.json", runtime_steps["Retain JSON evidence only"])


if __name__ == "__main__":
    unittest.main()
