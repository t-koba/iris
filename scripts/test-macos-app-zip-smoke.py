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
from unittest.mock import Mock, call, patch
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
        self.probe_results = iter(())
        self.now = 0
        self.enterContext(patch.object(VERIFY.tempfile, "tempdir", str(self.root)))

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
            self.assertEqual(args[1:3], ["-x", "-k"])
            self.extraction = Path(args[-1])
            candidate = Path(args[3])
            self.assertIn(candidate, (self.archive, self.extraction.parent / self.archive.name))
            self.assertEqual(candidate.read_bytes(), self.archive.read_bytes())
            executable = self.extraction / EXECUTABLE
            with zipfile.ZipFile(candidate) as bundle:
                executable.parent.mkdir(parents=True)
                executable.write_bytes(bundle.read(EXECUTABLE))
                executable.chmod(self.permissions)
        elif command == "/usr/bin/sw_vers":
            text = {"-productVersion": b"15.6.1\n", "-buildVersion": b"24G90\n"}[args[1]]
            return subprocess.CompletedProcess(args, 0, text)
        elif args[:2] == ["/usr/bin/xcrun", "swiftc"]:
            self.assertEqual(Path(args[-3]), SCRIPT.resolve().with_name("macos-installer-window.swift"))
            self.assertEqual(Path(args[-1]), self.extraction.parent / "window-probe")
        elif Path(command).name == "window-probe":
            self.assertEqual(args, [str(self.extraction.parent / "window-probe"), "123"])
            self.assertGreater(kwargs["timeout"], 0)
            self.assertLessEqual(kwargs["timeout"], 3)
            code = next(self.probe_results)
            if code is None:
                raise subprocess.TimeoutExpired(command, kwargs["timeout"])
            return subprocess.CompletedProcess(args, code)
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

    def setup_startup(self, probe_results=()):
        self.write_zip()
        self.checksum = self.archive.with_suffix(".zip.sha256")
        self.digest = hashlib.sha256(self.archive.read_bytes()).hexdigest()
        self.checksum.write_text(f"{self.digest}  {self.archive.name}\n", encoding="ascii")
        self.probe_results = iter(probe_results)

        def sleep(seconds):
            self.now += seconds

        self.enterContext(patch.object(VERIFY, "time", Mock(monotonic=lambda: self.now, sleep=sleep)))
        self.child = Mock(pid=123)
        self.child.poll.return_value = None
        self.launch = self.enterContext(patch.object(VERIFY.subprocess, "Popen", side_effect=self.launch_app))
        self.kill = self.enterContext(patch.object(VERIFY.os, "killpg"))
        self.report.parent.mkdir()

    def launch_app(self, args, **kwargs):
        work = self.extraction.parent
        self.assertEqual(args, [self.extraction / EXECUTABLE, work / "sample"])
        self.assertEqual((work / "sample/sample.txt").read_text(), "Iris ZIP startup rehearsal\n")
        self.assertEqual(kwargs["cwd"], work)
        self.assertTrue(kwargs["start_new_session"])
        env = kwargs["env"]
        self.assertEqual(set(env), {"HOME", "TMPDIR", "PATH", "LANG"})
        for directory, key in (("home", "HOME"), ("tmp", "TMPDIR")):
            self.assertEqual(Path(env[key]), work / directory)
            self.assertEqual(list(Path(env[key]).iterdir()), [])
        self.assertIn(["/usr/bin/codesign", "--verify", "--deep", "--strict", str(self.extraction / "Iris.app")],
                      [entry.args[0] for entry in self.tool.call_args_list])
        return self.child

    def assert_cleaned(self):
        self.assertEqual(list(self.root.glob("iris-zip-*")), [])

    def assert_stopped(self):
        self.assertEqual(self.kill.call_args_list, [call(123, VERIFY.signal.SIGTERM), call(123, VERIFY.signal.SIGKILL)])
        self.assertEqual(self.child.wait.call_args_list, [call(timeout=2), call(timeout=3)])
        self.assert_cleaned()

    def test_startup_binds_exact_zip_after_sustaining_window_and_cleanup(self):
        self.setup_startup([0, 1, 0, 0])
        self.child.wait.side_effect = [subprocess.TimeoutExpired("Iris", 2), -9]
        with patch.object(sys, "argv", [str(SCRIPT), "startup", "--zip", str(self.archive),
                                       "--mode", "unsigned", "--output", str(self.report)]):
            self.assertEqual(VERIFY.main(), 0)
        candidate = Path(self.tool.call_args_list[0].args[0][3])
        self.assertEqual(candidate, self.extraction.parent / self.archive.name)
        self.assertEqual(self.now, 3)
        self.assertEqual(json.loads(self.report.read_bytes()), {
            "schema": 1, "artifact": self.archive.name, "mode": "unsigned", "codesign": True,
            "bytes": self.archive.stat().st_size, "sha256": self.digest, "checksum": True,
            "macos_version": "15.6.1", "macos_build": "24G90",
            "startup": "observed sustained on-screen Iris window",
        })
        self.assert_stopped()

    def test_startup_checks_adjacent_release_digest_before_extraction_or_launch(self):
        self.setup_startup()
        valid = self.checksum.read_bytes()
        for content in (None, b"0" * 64 + valid[64:], valid + b"\n"):
            with self.subTest(content=content):
                self.report.write_text("stale success")
                if content is None:
                    self.checksum.unlink()
                else:
                    self.checksum.write_bytes(content)
                with self.assertRaisesRegex(VERIFY.VerificationError, "adjacent .*checksum"):
                    VERIFY.verify(self.archive, "unsigned", self.report, startup_seconds=3)
                self.assertFalse(self.report.exists())
                self.assert_cleaned()
        self.tool.assert_not_called()
        self.launch.assert_not_called()

    def test_startup_launch_error_removes_extracted_bundle_and_stale_evidence(self):
        self.setup_startup()
        self.report.write_text("stale success")
        self.launch.side_effect = OSError("synthetic launch error")
        with self.assertRaisesRegex(VERIFY.VerificationError, "could not launch extracted Iris"):
            VERIFY.verify(self.archive, "unsigned", self.report, startup_seconds=3)
        self.launch.assert_called_once()
        self.kill.assert_not_called()
        self.assertFalse(self.report.exists())
        self.assert_cleaned()

    def test_startup_rejects_a_live_process_without_sustained_visibility(self):
        self.setup_startup()
        for results, error in (([1, 1, 0], "did not sustain"), ([None], "probe timed out"),
                               ([2], "window list unavailable")):
            with self.subTest(results=results):
                self.probe_results = iter(results)
                self.kill.reset_mock()
                self.child.wait.reset_mock()
                with self.assertRaisesRegex(VERIFY.VerificationError, error):
                    VERIFY.verify(self.archive, "unsigned", self.report, startup_seconds=3)
                self.assertFalse(self.report.exists())
                self.assert_stopped()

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

    def test_startup_gates_tag_release_and_runs_in_tagless_rehearsal(self):
        release = (ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")
        runtime = (ROOT / ".github/workflows/macos-runtime-validation.yml").read_text(encoding="utf-8")
        runtime_steps = steps(job(runtime, "validate"))
        pretag = runtime_steps["Audit pinned production package"]
        command = "python3 scripts/macos-app-zip-smoke.py startup --zip dist/macos/Iris-macos.zip"
        report = "audit/macos-app-zip-startup.json"
        checksum = "shasum -a 256 Iris-macos.zip > Iris-macos.zip.sha256"
        self.assertLess(pretag.index("./scripts/package-macos-app.sh"), pretag.index(checksum))
        self.assertLess(pretag.index(checksum), pretag.index(command))
        self.assertIn(f"{command} --mode unsigned --output {report}", pretag)
        self.assertIn(report, runtime_steps["Retain JSON evidence only"])

        staged = steps(job(release, "package-macos"))["Stage macOS release assets"]
        self.assertIn("name: release-macos", staged)
        self.assertIn("dist/macos/Iris-macos.zip\n", staged)
        self.assertIn("dist/macos/Iris-macos.zip.sha256\n", staged)
        rehearsal = job(release, "rehearse-macos-installer")
        self.assertIn("needs: [release-preflight, package-macos]", rehearsal)
        self.assertIn("runs-on: macos-latest", rehearsal)
        self.assertNotRegex(rehearsal, r"(?m)^    if:")
        final = steps(rehearsal)
        download, startup, retain = ("Download final macOS release assets", "Launch final macOS ZIP app",
                                     "Retain macOS ZIP startup evidence")
        self.assertLess(list(final).index(download), list(final).index(startup))
        self.assertLess(list(final).index(startup), list(final).index(retain))
        self.assertIn("name: release-macos\n          path: dist/macos", final[download])
        self.assertIn("id: final_macos_assets", final[download])
        self.assertNotRegex(final[download], r"(?m)^        if:")
        self.assertEqual(re.findall(r"(?m)^        if: (.*)$", final[startup]), [
            "${{ !cancelled() && steps.final_macos_assets.outcome == 'success' }}",
        ])
        self.assertIn("SIGNING_MODE: ${{ needs.release-preflight.outputs.signing_mode }}", final[startup])
        self.assertEqual(final[startup].split("        run: >-\n", 1)[1].strip(),
                         f'{command}\n          --mode "$SIGNING_MODE" --output {report}')
        self.assertNotRegex(rehearsal, r"shasum|continue-on-error")
        self.assertIn("id: zip_startup", final[startup])
        self.assertIn("if: ${{ !cancelled() && steps.zip_startup.outcome == 'success' }}", final[retain])
        self.assertIn(f"path: {report}\n", final[retain])
        self.assertIn("name: audit-macos-app-zip-startup\n          if-no-files-found: error", final[retain])

        publish = job(release, "publish")
        # The tag filter must keep GitHub's implicit success() check on the required job.
        self.assertEqual(re.findall(r"(?m)^    if: (.*)$", publish), [
            "github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v')",
        ])
        requires = re.search(r"(?m)^    needs: \[(.*)\]$", publish)
        self.assertIsNotNone(requires)
        self.assertIn("rehearse-macos-installer", requires[1].split(", "))


if __name__ == "__main__":
    unittest.main()
