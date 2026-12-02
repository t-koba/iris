#!/usr/bin/env python3
"""Offline ZIP evidence and release contracts; never launch a real application."""

import contextlib
import hashlib
import importlib.util
import io
import json
import re
import stat
import sys
import tempfile
import unittest
import zipfile
from pathlib import Path
from unittest.mock import patch

sys.dont_write_bytecode = True
ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("windows_smoke", ROOT / "scripts/windows-installed-smoke.py")
SMOKE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(SMOKE)
PRODUCT = {"Iris.exe": b"synthetic exe", "pdfium.dll": b"synthetic DLL", "FFMPEG-NOTICE.md": b"synthetic notice"}


def digest(contents):
    return hashlib.sha256(contents).hexdigest()


class SharingViolation(OSError):
    @property
    def winerror(self):
        return 32


class FixtureCleanup(unittest.TestCase):
    def test_retries_only_bounded_windows_sharing_violations(self):
        class Fixture:
            def __init__(self):
                self.attempts = 0

            def cleanup(self):
                self.attempts += 1
                if self.attempts < 3:
                    raise SharingViolation("C:\\private\\runner\\fixture\\profile.lock")

        fixture = Fixture()
        with patch.object(SMOKE.time, "sleep") as sleep:
            SMOKE._cleanup_startup_fixture(fixture)
        self.assertEqual(fixture.attempts, 3)
        self.assertEqual([call.args[0] for call in sleep.call_args_list], [0.25, 0.5])

    def test_other_cleanup_errors_are_not_retried(self):
        class Fixture:
            attempts = 0

            def cleanup(self):
                self.attempts += 1
                raise OSError("cleanup failed")

        fixture = Fixture()
        with patch.object(SMOKE.time, "sleep") as sleep:
            with self.assertRaisesRegex(OSError, "cleanup failed"):
                SMOKE._cleanup_startup_fixture(fixture)
        self.assertEqual(fixture.attempts, 1)
        sleep.assert_not_called()

    def test_persistent_sharing_violation_fails_after_bounded_retries(self):
        class Fixture:
            attempts = 0

            def cleanup(self):
                self.attempts += 1
                raise SharingViolation("C:\\private\\runner\\fixture\\profile.lock")

        fixture = Fixture()
        with patch.object(SMOKE.time, "sleep") as sleep:
            with self.assertRaises(SharingViolation):
                SMOKE._cleanup_startup_fixture(fixture)
        self.assertEqual(fixture.attempts, len(SMOKE.FIXTURE_CLEANUP_RETRY_DELAYS) + 1)
        self.assertEqual(sleep.call_count, len(SMOKE.FIXTURE_CLEANUP_RETRY_DELAYS))

    def test_cleanup_failure_reports_only_safe_os_error(self):
        private_path = "C:\\private\\runner\\fixture\\profile.lock"
        failure = SMOKE._phase_failure("fixture_cleanup_failed", "could not remove the GUI startup fixture",
                                       SharingViolation(private_path))
        self.assertEqual(failure["os_error"], {"kind": "win32", "code": 32})
        self.assertNotIn(private_path, json.dumps(failure))
        self.assertNotIn("private", json.dumps(failure))


class Portable(unittest.TestCase):
    def setUp(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.zip = root / "Iris-windows.zip"
        self.inventory = root / "product-inventory.json"
        self.result = root / "release-package-result.json"
        self.dest = root / "extract"
        self.report = root / "windows-portable-startup.json"
        self.inventory.write_text(json.dumps({"files": [
            {"name": name, "bytes": len(data), "sha256": digest(data)} for name, data in PRODUCT.items()
        ]}), encoding="utf-8")
        self.stage(PRODUCT)

    def stage(self, files):
        with zipfile.ZipFile(self.zip, "w", compression=zipfile.ZIP_DEFLATED) as archive:
            for entry, data in files.items():
                archive.writestr(entry, data)
        self.bind_result()

    def bind_result(self, **changes):
        result = {"status": "pass", "entries": list(PRODUCT), "zip_sha256": digest(self.zip.read_bytes())}
        result.update(changes)
        self.result.write_text(json.dumps(result), encoding="utf-8")

    def extract(self):
        return SMOKE.extract_portable(self.zip, self.inventory, self.result, self.dest)

    def test_verified_zip_extracts_exact_files_into_new_directory(self):
        self.assertEqual(self.extract(), {
            "zip_sha256": digest(self.zip.read_bytes()), "zip_bytes": self.zip.stat().st_size,
            "inventory_sha256": digest(self.inventory.read_bytes()),
        })
        self.assertEqual({path.name: path.read_bytes() for path in self.dest.iterdir()}, PRODUCT)
        with self.assertRaises(FileExistsError):
            self.extract()

    def test_package_result_binding_is_mandatory(self):
        for changes in ({"zip_sha256": "0" * 64}, {"zip_sha256": "malformed"}, {"status": "fail"},
                        {"entries": ["iris.exe", "pdfium.dll", "FFMPEG-NOTICE.md"]}):
            with self.subTest(changes=changes):
                self.bind_result(**changes)
                with self.assertRaises(ValueError):
                    self.extract()
                self.assertFalse(self.dest.exists())

    def test_inventory_requires_exact_entries_sizes_and_hashes_even_with_matching_zip_hash(self):
        for files, error in (
            ({"Iris.exe": PRODUCT["Iris.exe"]}, "entry count"),
            (PRODUCT | {"unins000.exe": b"not portable"}, "entry count"),
            (PRODUCT | {"pdfium.dll": b"wrong length"}, "entry size"),
            (PRODUCT | {"pdfium.dll": PRODUCT["pdfium.dll"].upper()}, "entry SHA-256"),
        ):
            with self.subTest(error=error):
                self.stage(files)
                with self.assertRaisesRegex(ValueError, error):
                    self.extract()
        with patch.object(SMOKE, "MAX_ZIP_BYTES", sum(map(len, PRODUCT.values()))):
            with self.assertRaisesRegex(ValueError, "ZIP size out of bounds"):
                self.extract()

    def test_unsafe_entries_are_rejected_before_any_file_is_written(self):
        base = {name: data for name, data in PRODUCT.items() if name != "pdfium.dll"}
        symlink = zipfile.ZipInfo("pdfium.dll")
        symlink.external_attr = (stat.S_IFLNK | 0o777) << 16
        reparse = zipfile.ZipInfo("pdfium.dll")
        reparse.external_attr = stat.FILE_ATTRIBUTE_REPARSE_POINT
        for entry in ("../escape.dll", r"..\escape.dll", "/escape.dll", "dir/", "C:payload", "Iris.exe:stream",
                      "IRIS.EXE", "PDFIUM.DLL", "pdfium.dll.", "pdfium.dll ", "NUL.txt", symlink, reparse):
            with self.subTest(entry=entry):
                self.stage(base | {entry: PRODUCT["pdfium.dll"]})
                with self.assertRaisesRegex(ValueError, "ZIP entry"):
                    self.extract()
                self.assertFalse(self.dest.exists())
                self.assertFalse((self.dest.parent / "escape.dll").exists())
        self.stage(PRODUCT)
        self.zip.write_bytes(self.zip.read_bytes().replace(b"pdfium.dll", b"pdfium\0dll"))
        self.bind_result()
        with self.assertRaisesRegex(ValueError, "unsafe ZIP entry"):
            self.extract()
        self.assertFalse(self.dest.exists())

    def invoke_startup(self):
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            return SMOKE.main(["portable-startup", "--zip", str(self.zip), "--inventory", str(self.inventory),
                               "--result", str(self.result), "--output", str(self.report)])

    def test_startup_records_runner_and_binds_final_zip_only_after_launch_succeeds(self):
        launched = []
        windows = {"version": "10.0", "build": 26100}

        def launch(product, timeout, sustain, *, kind):
            self.assertEqual((timeout, sustain, kind), (45, 2, "portable"))
            self.assertEqual({p.name: p.read_bytes() for p in product.iterdir()}, PRODUCT)
            launched.append(product)
            return {name: {"status": "pass"} for name in SMOKE.STARTUP_PHASES}

        with (patch.object(SMOKE, "windows_version", return_value=windows),
              patch.object(SMOKE, "launch_product", side_effect=launch) as start):
            self.assertEqual(self.invoke_startup(), 0)
            start.assert_called_once()
            self.assertFalse(launched[0].parent.exists())
            record = json.loads(self.report.read_text(encoding="utf-8"))
            self.assertEqual(record["schema"], 2)
            self.assertEqual(record["windows"], windows)
            self.assertEqual(record["zip_sha256"], digest(self.zip.read_bytes()))
            SMOKE.check_portable(self.zip, self.report)
            original = self.zip.read_bytes()
            self.zip.write_bytes(original[:-1] + bytes([original[-1] ^ 1]))
            with self.assertRaisesRegex(ValueError, "does not match portable startup evidence"):
                SMOKE.check_portable(self.zip, self.report)
            self.assertEqual(self.invoke_startup(), 1)
            start.assert_called_once()  # Mismatched ZIP bytes never launch.
            self.zip.write_bytes(original)
            failure = {"status": "fail", "code": "window_timeout", "error": "no sustained window"}
            start.side_effect = None
            start.return_value = record["phases"] | {"startup": failure}
            self.assertEqual(self.invoke_startup(), 1)
            self.assertFalse(start.call_args.args[0].parent.exists())
            failed = json.loads(self.report.read_text(encoding="utf-8"))
            self.assertEqual(failed["status"], "fail")
            self.assertEqual(failed["phases"]["startup"], failure)
            self.assertEqual(failed["zip_sha256"], record["zip_sha256"])
            with self.assertRaisesRegex(ValueError, "unsuccessful portable startup evidence"):
                SMOKE.check_portable(self.zip, self.report)
            # A top-level pass cannot override failed or missing phases or an extraction error.
            for changes in ({"phases": failed["phases"]}, {"phases": {}}, {"error": "extraction failed"}):
                self.report.write_text(json.dumps(record | changes), encoding="utf-8")
                with self.assertRaisesRegex(ValueError, "unsuccessful portable startup evidence"):
                    SMOKE.check_portable(self.zip, self.report)
            self.report.unlink()
            with self.assertRaisesRegex(ValueError, "portable startup evidence missing"):
                SMOKE.check_portable(self.zip, self.report)


def job(workflow, name):
    return re.split(r"\n  [\w-]+:\n", workflow.split(f"\n  {name}:\n", 1)[1], maxsplit=1)[0]


def steps(job_text):
    return dict(block.split("\n", 1) for block in job_text.split("      - name: ")[1:])


class Workflow(unittest.TestCase):
    def test_portable_startup_is_independent_and_required_before_publication(self):
        release = (ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")
        rehearsal = job(release, "rehearse-windows-portable")
        self.assertIn("    needs: [release-preflight, windows-product-assets]\n", rehearsal)
        self.assertIn("    runs-on: windows-latest\n", rehearsal)
        self.assertIn("ref: ${{ needs.release-preflight.outputs.source_sha }}", rehearsal)
        self.assertIn("persist-credentials: false", rehearsal)
        self.assertNotRegex(rehearsal, r"(?m)^ +continue-on-error:|Iris-windows-setup\.exe|Start-Process")
        self.assertNotIn("portable-startup", job(release, "package-windows"))
        download, launch, retain = steps(rehearsal).values()
        self.assertNotRegex(download + launch, r"(?m)^ +if:")
        self.assertIn("uses: actions/download-artifact@", download)
        self.assertIn("name: windows-release-assets\n          path: verified/windows", download)
        for guard in ('GetFolderPath("ApplicationData")', 'GetFolderPath("LocalApplicationData")',
                      'Join-Path $roaming "Iris"', 'Join-Path $local "Iris"',
                      r'Join-Path $local "Programs\Iris"', 'Get-Item -LiteralPath $path -Force -ErrorAction Stop',
                      'throw "Windows portable startup requires no existing Iris profile or default installation"'):
            self.assertLess(launch.index(guard), launch.index("python -X utf8"))
        for arg in ("portable-startup", "--zip verified/windows/Iris-windows.zip",
                    "--inventory verified/windows/product-inventory.json",
                    "--result verified/windows/release-package-result.json", "--timeout-seconds 45 --visible-seconds 2",
                    "--output audit/windows-portable-startup.json", "if ($LASTEXITCODE -ne 0) { throw"):
            self.assertIn(arg, launch)
        self.assertIn("if: ${{ !cancelled() && hashFiles('audit/windows-portable-startup.json') != '' }}", retain)
        self.assertIn("uses: actions/upload-artifact@", retain)
        self.assertIn("name: audit-windows-portable-startup\n          if-no-files-found: error\n"
                      "          path: audit/windows-portable-startup.json", retain)

        publish = job(release, "publish")
        self.assertEqual(re.findall(r"(?m)^    if: (.*)$", publish), [
            "github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v')",
        ])  # Keep GitHub's implicit success() on every required job.
        needs = re.search(r"(?m)^    needs: \[(.*)\]$", publish)
        self.assertIsNotNone(needs)
        for required in ("rehearse-windows-portable", "package-windows"):
            self.assertIn(required, needs[1].split(", "))
        published = steps(publish)
        order = [list(published).index(name) for name in (
            "Download Windows portable startup evidence", "Download staged release assets",
            "Verify complete release set", "Gate publication on final Windows portable ZIP evidence",
            "Publish complete release",
        )]
        self.assertEqual(order, sorted(order))
        evidence = published["Download Windows portable startup evidence"]
        self.assertIn("uses: actions/download-artifact@", evidence)
        self.assertIn("name: audit-windows-portable-startup\n          path: audit/windows-portable", evidence)
        self.assertIn("path: dist/release", published["Download staged release assets"])
        gate = published["Gate publication on final Windows portable ZIP evidence"]
        self.assertEqual(gate.strip(), "run: >-\n          python3 -X utf8 scripts/windows-installed-smoke.py portable-check\n"
                         "          --zip dist/release/Iris-windows.zip --evidence audit/windows-portable/windows-portable-startup.json")
        for step in (evidence, published["Download staged release assets"], published["Publish complete release"]):
            self.assertNotRegex(step, r"(?m)^        (?:if|continue-on-error):")


if __name__ == "__main__":
    unittest.main()
