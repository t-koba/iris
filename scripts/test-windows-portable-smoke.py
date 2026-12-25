#!/usr/bin/env python3
"""Offline ZIP evidence and release contracts; never launch a real application."""

import contextlib
import hashlib
import importlib.util
import io
import json
import os
import re
import stat
import subprocess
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
PRODUCT = {
    "Iris.exe": b"synthetic exe",
    "pdfium.dll": b"synthetic DLL",
    "FFMPEG-NOTICE.md": b"synthetic notice",
    "THIRD-PARTY-NOTICES.txt": b"synthetic dependency notices",
}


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
                        {"entries": ["iris.exe", "pdfium.dll", "FFMPEG-NOTICE.md", "THIRD-PARTY-NOTICES.txt"]}):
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


PRODUCT_PREVIEW = {
    "Iris.exe": b"synthetic exe",
    "pdfium.dll": b"synthetic pdfium",
    "avcodec-62.dll": b"synthetic ffmpeg avcodec",
    "avformat-61.dll": b"synthetic ffmpeg avformat",
    "avutil-58.dll": b"synthetic ffmpeg avutil",
    "avdevice-62.dll": b"synthetic ffmpeg avdevice staged but unloaded",
    "avfilter-11.dll": b"synthetic ffmpeg avfilter staged but unloaded",
    "swscale-9.dll": b"synthetic ffmpeg swscale staged but unloaded",
    "swresample-6.dll": b"synthetic ffmpeg swresample staged but unloaded",
    "FFMPEG-NOTICE.md": b"synthetic notice",
    "THIRD-PARTY-NOTICES.txt": b"synthetic dependency notices",
}
# The version record below attests packed ffmpeg-next lib versions whose majors
# 62/61/58 name exactly the required versioned inventory entries; the binding
# requires only that required subset. The inventory additionally stages
# avdevice/avfilter/swscale/swresample siblings that a legitimate preview
# never loads (ffmpeg-next enables only codec/format/software-scaling), so
# they are neither required nor forbidden. Packed encoding is AV_VERSION_INT
# (major in the high 16 bits): 4070504 is 62.28.104 (pinned FFmpeg 8.1.4
# avcodec), 3999492 is 61.7.4, and 3808612 is 58.29.100.
FFMPEG_CLOSURE = ("avcodec-62.dll", "avformat-61.dll", "avutil-58.dll")
FFMPEG_STAGED_UNLOADED = ("avdevice-62.dll", "avfilter-11.dll", "swscale-9.dll",
                          "swresample-6.dll")
FFMPEG_RUNTIME = {"codec_version": 4070504, "format_version": 3999492, "util_version": 3808612,
                  "configuration": "synthetic", "license": "LGPL version 2.1 or later"}
PREVIEW_FIXTURES = ("landscape.jpg", "sample.jpg", "one-page.pdf", "bunny.mp4",
                    "canon-eos-r.cr3", "hevc.mp4")


class InstalledPreview(unittest.TestCase):
    @contextlib.contextmanager
    def fixture_root(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            self.install = root / "install"
            self.install.mkdir()
            for name, data in PRODUCT_PREVIEW.items():
                (self.install / name).write_bytes(data)
            self.inventory = root / "product-inventory.json"
            self.inventory.write_text(json.dumps({"files": [
                {"name": name, "bytes": len(data), "sha256": digest(data)}
                for name, data in PRODUCT_PREVIEW.items()]}), encoding="utf-8")
            self.setup = root / "Iris-windows-setup.exe"
            self.setup.write_bytes(b"exact setup bytes")
            self.result = root / "release-package-result.json"
            self.result.write_text(json.dumps({
                "status": "pass", "entries": list(PRODUCT_PREVIEW),
                "installer_sha256": digest(self.setup.read_bytes()),
                "installer_bytes": self.setup.stat().st_size}), encoding="utf-8")
            helper_dir = root / "preview-assets"
            helper_dir.mkdir()
            self.helper = helper_dir / "preview_corpus_smoke.exe"
            self.helper.write_bytes(b"validated helper")
            self.corpus = helper_dir / "corpus"
            self.corpus.mkdir()
            for fixture in PREVIEW_FIXTURES:
                (self.corpus / fixture).write_bytes(b"pinned " + fixture.encode())
            self.report = root / "windows-installer-preview.json"
            self.windows = {"version": "10.0", "build": 26100}
            self.captured = {}
            (root / "System32").mkdir()
            self.system32 = root / "System32"
            self.fake = self.fake_spawn(self.helper_stdout())
            yield root

    def setUp(self):
        self.enterContext(self.fixture_root())

    def helper_stdout(self, pdfium=None, passed=True, latency=5, runtimes=1, identity=None,
                        ffmpeg=None, ffmpeg_records=1):
        if pdfium is None:
            pdfium = str(self.install / "pdfium.dll")
        if ffmpeg is None:
            ffmpeg = [{"name": name, "path": str(self.install / name)} for name in FFMPEG_CLOSURE]
        if identity is None:
            identity = {"ffmpeg_runtime": dict(FFMPEG_RUNTIME)}
        lines = ["PREVIEW_CORRECTNESS " + json.dumps({
            "record": "iris.preview_correctness.v1", "passed": passed,
            "fixtures": [{"filename": name,
                          "sha256": digest(b"pinned " + name.encode()),
                          "size_bytes": len(b"pinned " + name.encode())}
                         for name in PREVIEW_FIXTURES],
            "identity": identity})]
        lines += ["PREVIEW_LATENCY " + json.dumps({"record": "iris.preview_latency.v1"})] * latency
        lines += ["PREVIEW_PDFIUM_RUNTIME " + json.dumps({"path": pdfium, "required": True})] * runtimes
        lines += ["PREVIEW_FFMPEG_RUNTIME " + json.dumps({"modules": ffmpeg})] * ffmpeg_records
        return "\n".join(lines) + "\n"

    def fake_spawn(self, stdout):
        def spawn(argv, *, cwd, env, capture_output, text, encoding, errors, check, timeout):
            self.assertEqual(argv, [str(self.helper.resolve()), str(self.corpus.resolve())])
            self.assertEqual(cwd, str(self.corpus.resolve()))
            self.assertEqual(timeout, 300)
            self.captured["env"] = env
            return subprocess.CompletedProcess(argv, 0, stdout, "")
        return spawn

    def stage_tools(self, destination):
        destination = Path(destination)
        destination.mkdir(parents=True, exist_ok=True)
        (destination / "rustc.exe").write_bytes(b"compiler")
        (destination / "std.dll").write_bytes(b"compiler dll")

    def invoke(self, **changes):
        args = {"command": "installed-preview", "inventory": self.inventory,
                "result": self.result, "output": self.report, "install_dir": self.install,
                "setup": self.setup, "helper": self.helper, "corpus": self.corpus,
                "smoke_timeout_seconds": 300}
        args.update(changes)
        namespace = type("Args", (), args)()
        with (patch.object(SMOKE, "windows_version", return_value=self.windows),
              patch.object(SMOKE, "windows_system_dirs", return_value=[self.system32]),
              patch.object(SMOKE, "stage_rustc_tools", side_effect=self.stage_tools),
              patch.object(SMOKE.subprocess, "run", side_effect=self.fake),
              patch.dict(os.environ, {"IRIS_PREVIEW_LATENCY_WARMUPS": "2",
                                      "IRIS_PREVIEW_LATENCY_SAMPLES": "21",
                                      "IRIS_PDFIUM_REQUIRE_LIBRARY": "stale",
                                      "PATH": "stale-validation-stage",
                                      "GH_TOKEN": "stale"})):
            return SMOKE.installed_preview_record(namespace)

    def check(self, setup=None, report=None):
        return SMOKE.check_installed_preview(setup or self.setup, report or self.report)

    def test_success_binds_setup_inventory_and_installed_runtime(self):
        record = self.invoke()
        self.assertEqual(record["status"], "pass")
        self.assertNotIn("error", record)
        self.assertEqual(record["windows"], self.windows)
        self.assertEqual(record["installer_sha256"], digest(self.setup.read_bytes()))
        self.assertEqual(record["installer_bytes"], self.setup.stat().st_size)
        self.assertEqual(record["inventory_sha256"], digest(self.inventory.read_bytes()))
        self.assertEqual(record["helper_sha256"], digest(self.helper.read_bytes()))
        self.assertEqual(record["helper_bytes"], self.helper.stat().st_size)
        self.assertEqual(record["smoke_timeout_seconds"], 300)
        self.assertEqual(set(record["phases"]), set(SMOKE.PREVIEW_PHASES))
        self.assertTrue(all(phase == {"status": "pass"} for phase in record["phases"].values()))
        self.assertEqual(record["ffmpeg_runtime"]["codec_version"], 4070504)
        self.assertEqual(record["pdfium_runtime"]["required"], True)
        self.assertEqual(Path(record["pdfium_runtime"]["path"]).resolve(),
                         (self.install / "pdfium.dll").resolve())
        self.assertIn({"name": "avcodec-62.dll",
                       "sha256": digest(PRODUCT_PREVIEW["avcodec-62.dll"])},
                      record["installed_dlls"])
        self.assertEqual(record["ffmpeg_modules"],
                         [{"name": name, "path": str((self.install / name).resolve())}
                          for name in FFMPEG_CLOSURE])
        self.assertEqual([row["filename"] for row in record["corpus"]["fixtures"]],
                         list(PREVIEW_FIXTURES))
        self.report.write_text(json.dumps(record), encoding="utf-8")
        self.check()
        self.setup.write_bytes(b"tampered setup bytes")
        with self.assertRaisesRegex(ValueError, "does not match installed preview evidence"):
            self.check()

    def test_native_search_is_confined_to_installed_tree_and_system_dirs(self):
        record = self.invoke()
        self.assertEqual(record["status"], "pass")
        env = self.captured["env"]
        self.assertNotIn("GH_TOKEN", env)
        self.assertNotIn("GITHUB_TOKEN", env)
        path_entries = env["PATH"].split(os.pathsep)
        self.assertEqual(len(path_entries), 3)
        self.assertEqual(path_entries[0], str(self.install.resolve()))
        self.assertIn("iris-preview-tools-", path_entries[1])
        self.assertEqual(path_entries[2], str(self.system32))
        self.assertNotIn("stale-validation-stage", env["PATH"])
        self.assertEqual(env[SMOKE.RUNTIME_ENV],
                         str((self.install / "pdfium.dll").resolve()))

    def test_helper_inside_installed_tree_is_rejected(self):
        inside = self.install / "preview_corpus_smoke.exe"
        inside.write_bytes(b"validated helper")
        record = self.invoke(helper=inside)
        self.assertEqual(record["status"], "fail")
        self.assertIn("outside the installed tree", record["error"])

    def test_helper_directory_must_not_shadow_installed_dlls(self):
        (self.helper.parent / "pdfium.dll").write_bytes(b"shadow")
        record = self.invoke()
        self.assertEqual(record["status"], "fail")
        self.assertIn("shadows installed product DLL", record["error"])

    def test_foreign_pdfium_runtime_is_rejected(self):
        shadow = self.system32 / "pdfium.dll"
        shadow.write_bytes(b"system fallback")
        self.fake = self.fake_spawn(self.helper_stdout(pdfium=str(shadow)))
        record = self.invoke()
        self.assertEqual(record["status"], "fail")
        self.assertIn("not the staged candidate", record["error"])

    def test_missing_ffmpeg_identity_is_rejected(self):
        self.fake = self.fake_spawn(self.helper_stdout(identity={"ffmpeg_runtime": None}))
        record = self.invoke()
        self.assertEqual(record["status"], "fail")
        self.assertIn("FFmpeg runtime identity", record["error"])

    def test_missing_ffmpeg_attribution_is_rejected(self):
        for stdout, error in (
            (self.helper_stdout(ffmpeg_records=0), "PREVIEW_FFMPEG_RUNTIME"),
            (self.helper_stdout(ffmpeg_records=2), "PREVIEW_FFMPEG_RUNTIME"),
            (self.helper_stdout(ffmpeg=[]), "module list"),
            (self.helper_stdout(ffmpeg="not-a-list"), "module list"),
        ):
            with self.subTest(error=error):
                self.fake = self.fake_spawn(stdout)
                record = self.invoke()
                self.assertEqual(record["status"], "fail")
                self.assertIn(error, record["error"])

    def test_foreign_ffmpeg_module_is_rejected(self):
        shadow = self.system32 / "avcodec-62.dll"
        shadow.write_bytes(b"system fallback")
        self.fake = self.fake_spawn(self.helper_stdout(
            ffmpeg=[{"name": "avcodec-62.dll", "path": str(shadow)}]))
        record = self.invoke()
        self.assertEqual(record["status"], "fail")
        self.assertIn("outside the verified install tree", record["error"])

    def test_tampered_ffmpeg_module_is_rejected(self):
        (self.install / "avcodec-62.dll").write_bytes(b"tampered ffmpeg bytes")
        record = self.invoke()
        self.assertEqual(record["status"], "fail")
        self.assertIn("installed product file differs", record["error"])

    def test_binding_rehash_rejects_bytes_swapped_after_payload_verification(self):
        expected, _ = SMOKE._load_inventory(self.inventory)
        (self.install / "avcodec-62.dll").write_bytes(b"swapped after verification")
        record = {"modules": [{"name": name, "path": str(self.install / name)}
                              for name in FFMPEG_CLOSURE]}
        with self.assertRaisesRegex(ValueError, "differs from inventory"):
            SMOKE.require_ffmpeg_binding(record, self.install, expected, dict(FFMPEG_RUNTIME))

    def test_unknown_ffmpeg_module_is_rejected(self):
        # An in-tree file outside the inventory never passes payload
        # verification, so the binding gate is exercised directly here.
        extra = self.install / "avcodec-99.dll"
        extra.write_bytes(b"unlisted ffmpeg build")
        expected, _ = SMOKE._load_inventory(self.inventory)
        record = {"modules": [{"name": "avcodec-99.dll", "path": str(extra)}]}
        with self.assertRaisesRegex(ValueError, "not a product file"):
            SMOKE.require_ffmpeg_binding(record, self.install, expected, dict(FFMPEG_RUNTIME))

    def test_incomplete_ffmpeg_attribution_is_rejected(self):
        # A lone avcodec module without the attested avformat/avutil must
        # fail: the binding requires every version-attested module, not just one.
        self.fake = self.fake_spawn(self.helper_stdout(
            ffmpeg=[{"name": "avcodec-62.dll",
                     "path": str(self.install / "avcodec-62.dll")}]))
        record = self.invoke()
        self.assertEqual(record["status"], "fail")
        self.assertIn("missing from runtime attribution", record["error"])

    def test_shipped_but_unloaded_stems_are_neither_required_nor_forbidden(self):
        # The inventory stages avdevice/avfilter/swscale/swresample siblings
        # that a legitimate preview never loads: the default attribution
        # reports only the version-attested required subset and must pass.
        expected, _ = SMOKE._load_inventory(self.inventory)
        for name in FFMPEG_STAGED_UNLOADED:
            self.assertIn(name.lower(), expected)
        closure = SMOKE.expected_ffmpeg_closure(expected, dict(FFMPEG_RUNTIME))
        self.assertEqual(sorted(closure.values()), sorted(FFMPEG_CLOSURE))
        record = self.invoke()
        self.assertEqual(record["status"], "pass")
        self.assertEqual([module["name"] for module in record["ffmpeg_modules"]],
                         list(FFMPEG_CLOSURE))
        # Reporting an inventoried staged sibling alongside the required set
        # is allowed (loaded, but still inventoried and byte-identical).
        reported = ([{"name": name, "path": str(self.install / name)}
                     for name in FFMPEG_CLOSURE]
                    + [{"name": FFMPEG_STAGED_UNLOADED[0],
                        "path": str(self.install / FFMPEG_STAGED_UNLOADED[0])}])
        bound = SMOKE.require_ffmpeg_binding(
            {"modules": reported}, self.install, expected, dict(FFMPEG_RUNTIME))
        self.assertEqual([module["name"] for module in bound],
                         list(FFMPEG_CLOSURE) + [FFMPEG_STAGED_UNLOADED[0]])

    def test_missing_avformat_attribution_is_rejected(self):
        # Required avformat missing from the report (avcodec+avutil only)
        # must fail even though the inventory stages the full closure.
        self.fake = self.fake_spawn(self.helper_stdout(
            ffmpeg=[{"name": name, "path": str(self.install / name)}
                    for name in ("avcodec-62.dll", "avutil-58.dll")]))
        record = self.invoke()
        self.assertEqual(record["status"], "fail")
        self.assertIn("missing from runtime attribution", record["error"])
        expected, _ = SMOKE._load_inventory(self.inventory)
        with self.assertRaisesRegex(ValueError, "missing from runtime attribution"):
            SMOKE.require_ffmpeg_binding(
                {"modules": [{"name": name, "path": str(self.install / name)}
                             for name in ("avcodec-62.dll", "avutil-58.dll")]},
                self.install, expected, dict(FFMPEG_RUNTIME))

    def test_foreign_avdevice_module_is_rejected(self):
        # A reported avdevice build outside the inventory is foreign even
        # though its stem is approved: the binding stays fail-closed.
        extra = self.install / "avdevice-99.dll"
        extra.write_bytes(b"foreign avdevice build")
        expected, _ = SMOKE._load_inventory(self.inventory)
        record = {"modules": ([{"name": name, "path": str(self.install / name)}
                               for name in FFMPEG_CLOSURE]
                              + [{"name": "avdevice-99.dll", "path": str(extra)}])}
        with self.assertRaisesRegex(ValueError, "not a product file"):
            SMOKE.require_ffmpeg_binding(record, self.install, expected, dict(FFMPEG_RUNTIME))

    def test_duplicate_ffmpeg_record_is_rejected(self):
        self.fake = self.fake_spawn(self.helper_stdout(ffmpeg_records=2))
        record = self.invoke()
        self.assertEqual(record["status"], "fail")
        self.assertIn("exactly one PREVIEW_FFMPEG_RUNTIME", record["error"])

    def test_ffmpeg_enumeration_error_record_is_rejected(self):
        # The helper fails closed by emitting no record on enumeration error;
        # an explicit error-shaped record without a module list is rejected too.
        for stdout, error in (
            (self.helper_stdout(ffmpeg_records=0), "exactly one PREVIEW_FFMPEG_RUNTIME"),
            (self.helper_stdout(ffmpeg={"error": "ffmpeg_enumeration_failed"}), "module list"),
        ):
            with self.subTest(error=error):
                self.fake = self.fake_spawn(stdout)
                record = self.invoke()
                self.assertEqual(record["status"], "fail")
                self.assertIn(error, record["error"])

    def test_ffmpeg_closure_must_match_attested_runtime(self):
        # The version record attests packed avutil 99.1.0, but the inventory
        # ships avutil-58.dll: the closure does not match the attested runtime.
        runtime = dict(FFMPEG_RUNTIME, util_version=(99 << 16) | (1 << 8) | 0)
        self.fake = self.fake_spawn(self.helper_stdout(identity={"ffmpeg_runtime": runtime}))
        record = self.invoke()
        self.assertEqual(record["status"], "fail")
        self.assertIn("does not match the attested runtime", record["error"])

    def test_packed_ffmpeg_versions_resolve_to_major_dlls(self):
        # Regression: the helper records raw packed lib versions
        # (AV_VERSION_INT, major in the high 16 bits), not bare majors.
        # Packed 62.28.104 / 61.7.4 / 58.29.100 must name the
        # avcodec-62/avformat-61/avutil-58.dll inventory entries.
        expected, _ = SMOKE._load_inventory(self.inventory)
        closure = SMOKE.expected_ffmpeg_closure(expected, dict(FFMPEG_RUNTIME))
        self.assertEqual(sorted(closure.values()), sorted(FFMPEG_CLOSURE))
        for field, major in (("codec_version", 62), ("format_version", 61),
                             ("util_version", 58)):
            packed = FFMPEG_RUNTIME[field]
            self.assertEqual(packed >> 16, major)
        record = self.invoke()
        self.assertEqual(record["status"], "pass")
        self.assertEqual(record["ffmpeg_runtime"]["codec_version"] >> 16, 62)
        self.assertEqual(record["ffmpeg_runtime"]["format_version"] >> 16, 61)
        self.assertEqual(record["ffmpeg_runtime"]["util_version"] >> 16, 58)

    def test_bare_major_ffmpeg_versions_are_rejected(self):
        # Bare majors (62/61/58) are not a real encoding: as packed values
        # their major is 0, so the closure must reject them fail-closed.
        for field, bare in (("codec_version", 62), ("format_version", 61),
                            ("util_version", 58)):
            with self.subTest(field=field):
                expected, _ = SMOKE._load_inventory(self.inventory)
                with self.assertRaisesRegex(ValueError, "does not match the attested runtime"):
                    SMOKE.expected_ffmpeg_closure(expected, dict(FFMPEG_RUNTIME, **{field: bare}))
                runtime = dict(FFMPEG_RUNTIME, **{field: bare})
                self.fake = self.fake_spawn(self.helper_stdout(identity={"ffmpeg_runtime": runtime}))
                record = self.invoke()
                self.assertEqual(record["status"], "fail")
                self.assertIn("does not match the attested runtime", record["error"])
        self.fake = self.fake_spawn(self.helper_stdout())

    def test_out_of_range_ffmpeg_versions_are_rejected(self):
        expected, _ = SMOKE._load_inventory(self.inventory)
        for bad in (0, -1, 1 << 32, True, "4070504", None):
            with self.subTest(bad=bad):
                with self.assertRaisesRegex(
                        ValueError, "missing from preview evidence|does not match"):
                    SMOKE.expected_ffmpeg_closure(
                        expected, dict(FFMPEG_RUNTIME, codec_version=bad))

    def test_non_ffmpeg_reported_module_is_rejected(self):
        expected, _ = SMOKE._load_inventory(self.inventory)
        record = {"modules": [{"name": name, "path": str(self.install / name)}
                              for name in FFMPEG_CLOSURE]
                  + [{"name": "pdfium.dll", "path": str(self.install / "pdfium.dll")}]}
        with self.assertRaisesRegex(ValueError, "not an FFmpeg library"):
            SMOKE.require_ffmpeg_binding(record, self.install, expected, dict(FFMPEG_RUNTIME))

    def test_stale_ffmpeg_evidence_cannot_pass_final_setup(self):
        record = self.invoke()
        self.report.write_text(json.dumps(record), encoding="utf-8")
        self.check()
        report = json.loads(self.report.read_text(encoding="utf-8"))
        report["ffmpeg_modules"] = []
        self.report.write_text(json.dumps(report), encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "unsuccessful installed preview evidence"):
            self.check()

    def test_record_counts_are_enforced(self):
        for stdout, error in (
            (self.helper_stdout(latency=4), "PREVIEW_LATENCY records"),
            (self.helper_stdout(passed=False), "did not pass"),
            (self.helper_stdout(runtimes=0), "PREVIEW_PDFIUM_RUNTIME"),
        ):
            with self.subTest(error=error):
                self.fake = self.fake_spawn(stdout)
                record = self.invoke()
                self.assertEqual(record["status"], "fail")
                self.assertIn(error, record["error"])

    def test_helper_name_and_corpus_pins_are_enforced(self):
        renamed = self.helper.parent / "other.exe"
        self.helper.rename(renamed)
        record = self.invoke(helper=renamed)
        self.assertEqual(record["status"], "fail")
        self.assertIn("is not preview_corpus_smoke.exe", record["error"])
        self.helper.write_bytes(b"validated helper")
        (self.corpus / "bunny.mp4").unlink()
        record = self.invoke()
        self.assertEqual(record["status"], "fail")
        self.assertIn("fixture missing", record["error"])

    def test_failed_preview_evidence_cannot_pass_final_setup(self):
        record = self.invoke()
        record["status"] = "fail"
        self.report.write_text(json.dumps(record), encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "unsuccessful installed preview evidence"):
            self.check()
        self.report.unlink()
        with self.assertRaisesRegex(ValueError, "installed preview evidence missing"):
            self.check()

    def test_cli_rejects_unbounded_smoke_timeout(self):
        argv = ["installed-preview", "--install-dir", str(self.install),
                "--inventory", str(self.inventory), "--result", str(self.result),
                "--setup", str(self.setup), "--helper", str(self.helper),
                "--corpus", str(self.corpus), "--output", str(self.report),
                "--smoke-timeout-seconds", "0"]
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit) as exited:
                SMOKE.main(argv)
        self.assertEqual(exited.exception.code, 2)

    def test_helper_failure_preserves_payload_and_diagnostic_tail(self):
        filler = "x" * 1500
        suffix = "DIAG-END-9f3a7c2e"
        stdout = self.helper_stdout() + filler + suffix
        stderr = "helper stderr " + "y" * 800 + suffix

        def failing_spawn(argv, *, cwd, env, capture_output, text, encoding,
                          errors, check, timeout):
            self.assertEqual(argv, [str(self.helper.resolve()), str(self.corpus.resolve())])
            self.assertEqual(cwd, str(self.corpus.resolve()))
            self.assertEqual(timeout, 300)
            self.captured["env"] = env
            return subprocess.CompletedProcess(argv, 1, stdout, stderr)

        self.fake = failing_spawn
        record = self.invoke()
        self.assertEqual(record["status"], "fail")
        self.assertEqual(record["phases"]["payload_verification"], {"status": "pass"})
        self.assertEqual(record["phases"]["preview_smoke"]["status"], "fail")
        self.assertIn("exit code 1", record["phases"]["preview_smoke"]["error"])
        self.assertEqual(record["phases"]["runtime_binding"], {"status": "not_run"})
        self.assertIn("exit code 1", record["error"])
        tail = record.get("preview_output_tail")
        self.assertIsNotNone(tail)
        self.assertLessEqual(len(tail), SMOKE.PREVIEW_TAIL_CHARS)
        self.assertEqual(tail, f"{stdout}\n{stderr}"[-SMOKE.PREVIEW_TAIL_CHARS:])
        self.assertTrue(tail.endswith(suffix))
        # The short summary must not embed the bounded tail.
        self.assertNotIn(suffix, record["error"])
        self.assertNotIn(suffix, record["phases"]["preview_smoke"]["error"])
        # The failure record is still written through the CLI with a non-zero exit.
        self.fake = failing_spawn
        argv = ["installed-preview", "--install-dir", str(self.install),
                "--inventory", str(self.inventory), "--result", str(self.result),
                "--setup", str(self.setup), "--helper", str(self.helper),
                "--corpus", str(self.corpus), "--output", str(self.report),
                "--smoke-timeout-seconds", "300"]
        with (patch.object(SMOKE, "windows_version", return_value=self.windows),
              patch.object(SMOKE, "windows_system_dirs", return_value=[self.system32]),
              patch.object(SMOKE, "stage_rustc_tools", side_effect=self.stage_tools),
              patch.object(SMOKE.subprocess, "run", side_effect=self.fake),
              patch.dict(os.environ, {"IRIS_PREVIEW_LATENCY_WARMUPS": "2",
                                      "IRIS_PREVIEW_LATENCY_SAMPLES": "21"}),
              contextlib.redirect_stdout(io.StringIO()),
              contextlib.redirect_stderr(io.StringIO())):
            code = SMOKE.main(argv)
        self.assertEqual(code, 1)
        written = json.loads(self.report.read_text(encoding="utf-8"))
        self.assertEqual(written["status"], "fail")
        self.assertEqual(written["phases"]["payload_verification"], {"status": "pass"})
        self.assertEqual(written["phases"]["preview_smoke"]["status"], "fail")
        self.assertEqual(written["phases"]["runtime_binding"], {"status": "not_run"})
        self.assertTrue(written["preview_output_tail"].endswith(suffix))
        with self.assertRaisesRegex(ValueError, "unsuccessful installed preview evidence"):
            self.check(report=self.report)

    def test_helper_timeout_marks_preview_smoke_fail(self):
        def timeout_spawn(argv, *, cwd, env, capture_output, text, encoding,
                          errors, check, timeout):
            raise subprocess.TimeoutExpired(argv, timeout)

        self.fake = timeout_spawn
        record = self.invoke()
        self.assertEqual(record["status"], "fail")
        self.assertEqual(record["phases"]["payload_verification"], {"status": "pass"})
        self.assertEqual(record["phases"]["preview_smoke"]["status"], "fail")
        self.assertIn("timed out", record["phases"]["preview_smoke"]["error"].lower())
        self.assertEqual(record["phases"]["runtime_binding"], {"status": "not_run"})
        self.assertNotIn("preview_output_tail", record)

    def test_helper_timeout_preserves_progress_tail(self):
        filler = "x" * 1500
        suffix = "TIMEOUT-PROGRESS-END-9f3a7c2e"
        stdout = "rendering landscape.jpg\n" + filler + suffix
        stderr = "helper stderr " + "y" * 800 + suffix

        def timeout_spawn(argv, *, cwd, env, capture_output, text, encoding,
                          errors, check, timeout):
            self.assertEqual(argv, [str(self.helper.resolve()), str(self.corpus.resolve())])
            self.assertEqual(cwd, str(self.corpus.resolve()))
            self.assertEqual(timeout, 300)
            raise subprocess.TimeoutExpired(argv, timeout, output=stdout, stderr=stderr)

        self.fake = timeout_spawn
        record = self.invoke()
        self.assertEqual(record["status"], "fail")
        self.assertEqual(record["phases"]["payload_verification"], {"status": "pass"})
        self.assertEqual(record["phases"]["preview_smoke"]["status"], "fail")
        self.assertIn("timed out", record["phases"]["preview_smoke"]["error"].lower())
        self.assertEqual(record["phases"]["runtime_binding"], {"status": "not_run"})
        tail = record.get("preview_output_tail")
        self.assertIsNotNone(tail)
        self.assertLessEqual(len(tail), SMOKE.PREVIEW_TAIL_CHARS)
        self.assertEqual(tail, f"{stdout}\n{stderr}"[-SMOKE.PREVIEW_TAIL_CHARS:])
        self.assertTrue(tail.endswith(suffix))
        # The short summary must not embed the bounded tail.
        self.assertNotIn(suffix, record["phases"]["preview_smoke"]["error"])
        self.assertNotIn(suffix, record["error"])

    def test_helper_timeout_bytes_payloads_are_decoded(self):
        suffix = "TIMEOUT-BYTES-END-4b1d8f0a"
        stdout = ("rendering bunny.mp4\n" + "x" * 1500 + suffix).encode("utf-8")
        stderr = ("helper stderr " + "y" * 800 + suffix).encode("utf-8") + b"\xff\xfe"

        def timeout_spawn(argv, *, cwd, env, capture_output, text, encoding,
                          errors, check, timeout):
            raise subprocess.TimeoutExpired(argv, timeout, output=stdout, stderr=stderr)

        self.fake = timeout_spawn
        record = self.invoke()
        self.assertEqual(record["status"], "fail")
        self.assertEqual(record["phases"]["preview_smoke"]["status"], "fail")
        self.assertIn("timed out", record["phases"]["preview_smoke"]["error"].lower())
        expected = (f"{stdout.decode('utf-8', errors='replace')}\n"
                    f"{stderr.decode('utf-8', errors='replace')}")[-SMOKE.PREVIEW_TAIL_CHARS:]
        self.assertEqual(record.get("preview_output_tail"), expected)
        self.assertTrue(record["preview_output_tail"].endswith("\ufffd\ufffd"))
        self.assertLessEqual(len(record["preview_output_tail"]), SMOKE.PREVIEW_TAIL_CHARS)

    def test_helper_timeout_empty_payloads_degrade_gracefully(self):
        for output, stderr in ((None, None), ("", ""), (None, ""), ("", None), (b"", b"")):
            with self.subTest(output=output, stderr=stderr):
                def timeout_spawn(argv, *, cwd, env, capture_output, text, encoding,
                                  errors, check, timeout, _output=output, _stderr=stderr):
                    raise subprocess.TimeoutExpired(argv, timeout, output=_output, stderr=_stderr)

                self.fake = timeout_spawn
                record = self.invoke()
                self.assertEqual(record["status"], "fail")
                self.assertEqual(record["phases"]["payload_verification"], {"status": "pass"})
                self.assertEqual(record["phases"]["preview_smoke"]["status"], "fail")
                self.assertIn("timed out", record["phases"]["preview_smoke"]["error"].lower())
                self.assertEqual(record["phases"]["runtime_binding"], {"status": "not_run"})
                self.assertNotIn("preview_output_tail", record)

    def test_helper_timeout_legacy_path_raises_with_bounded_tail(self):
        suffix = "TIMEOUT-LEGACY-END-7c2e9a1b"
        stdout = "rendering sample.jpg\n" + "x" * 1500 + suffix
        stderr = "helper stderr " + suffix

        def timeout_spawn(argv, *, cwd, env, capture_output, text, encoding,
                          errors, check, timeout):
            raise subprocess.TimeoutExpired(argv, timeout, output=stdout, stderr=stderr)

        args = {"command": "installed-preview", "inventory": self.inventory,
                "result": self.result, "output": self.report, "install_dir": self.install,
                "setup": self.setup, "helper": self.helper, "corpus": self.corpus,
                "smoke_timeout_seconds": 300}
        namespace = type("Args", (), args)()
        with (patch.object(SMOKE, "windows_version", return_value=self.windows),
              patch.object(SMOKE, "windows_system_dirs", return_value=[self.system32]),
              patch.object(SMOKE, "stage_rustc_tools", side_effect=self.stage_tools),
              patch.object(SMOKE.subprocess, "run", side_effect=timeout_spawn),
              patch.dict(os.environ, {"IRIS_PREVIEW_LATENCY_WARMUPS": "2",
                                      "IRIS_PREVIEW_LATENCY_SAMPLES": "21"})):
            with self.assertRaisesRegex(ValueError, "timed out"):
                SMOKE.run_installed_preview(namespace, None)
        try:
            with (patch.object(SMOKE, "windows_version", return_value=self.windows),
                  patch.object(SMOKE, "windows_system_dirs", return_value=[self.system32]),
                  patch.object(SMOKE, "stage_rustc_tools", side_effect=self.stage_tools),
                  patch.object(SMOKE.subprocess, "run", side_effect=timeout_spawn),
                  patch.dict(os.environ, {"IRIS_PREVIEW_LATENCY_WARMUPS": "2",
                                          "IRIS_PREVIEW_LATENCY_SAMPLES": "21"})):
                SMOKE.run_installed_preview(namespace, None)
        except ValueError as exc:
            self.assertIn("timed out", str(exc).lower())
            self.assertIn(suffix, str(exc))
            self.assertLessEqual(len(str(exc)), len("preview smoke timed out: ") + SMOKE.PREVIEW_TAIL_CHARS)

    def test_payload_failure_leaves_later_stages_not_run(self):
        (self.install / "avcodec-62.dll").write_bytes(b"tampered ffmpeg bytes")
        record = self.invoke()
        self.assertEqual(record["status"], "fail")
        self.assertEqual(record["phases"]["payload_verification"]["status"], "fail")
        self.assertIn("installed product file differs", record["phases"]["payload_verification"]["error"])
        self.assertEqual(record["phases"]["preview_smoke"], {"status": "not_run"})
        self.assertEqual(record["phases"]["runtime_binding"], {"status": "not_run"})
        self.assertIn("installed product file differs", record["error"])
        self.assertNotIn("preview_output_tail", record)

    def test_success_phases_unchanged(self):
        record = self.invoke()
        self.assertEqual(record["status"], "pass")
        self.assertNotIn("error", record)
        self.assertEqual(record["phases"],
                         {name: {"status": "pass"} for name in SMOKE.PREVIEW_PHASES})
        self.assertNotIn("preview_output_tail", record)
        self.report.write_text(json.dumps(record), encoding="utf-8")
        self.check()


def job(workflow, name):
    return re.split(r"\n  [\w-]+:\n", workflow.split(f"\n  {name}:\n", 1)[1], maxsplit=1)[0]


def steps(job_text):
    return dict(block.split("\n", 1) for block in job_text.split("      - name: ")[1:])


class Workflow(unittest.TestCase):
    def test_portable_startup_is_independent_and_required_by_release_verification(self):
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

        verifier = job(release, "verify-release")
        self.assertNotRegex(verifier, r"(?m)^    if:")  # Both events require successful rehearsal.
        needs = re.search(r"(?m)^    needs: \[(.*)\]$", verifier)
        self.assertIsNotNone(needs)
        for required in ("rehearse-windows-portable", "package-windows"):
            self.assertIn(required, needs[1].split(", "))
        verified = steps(verifier)
        order = [list(verified).index(name) for name in (
            "Download Windows portable startup evidence", "Download staged release assets",
            "Verify complete release set", "Verify final Windows portable ZIP evidence",
        )]
        self.assertEqual(order, sorted(order))
        evidence = verified["Download Windows portable startup evidence"]
        self.assertIn("uses: actions/download-artifact@", evidence)
        self.assertIn("name: audit-windows-portable-startup\n          path: audit/windows-portable", evidence)
        self.assertIn("path: dist/release", verified["Download staged release assets"])
        gate = verified["Verify final Windows portable ZIP evidence"]
        self.assertEqual(gate.strip(), "run: >-\n          python3 -X utf8 scripts/windows-installed-smoke.py portable-check\n"
                         "          --zip dist/release/Iris-windows.zip --evidence audit/windows-portable/windows-portable-startup.json")
        for step in (evidence, verified["Download staged release assets"], gate):
            self.assertNotRegex(step, r"(?m)^        (?:if|continue-on-error):")


if __name__ == "__main__":
    unittest.main()
