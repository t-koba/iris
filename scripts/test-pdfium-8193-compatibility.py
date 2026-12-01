#!/usr/bin/env python3
"""Offline contracts for the dispatch-only PDFium runtime gate."""

from contextlib import redirect_stderr, redirect_stdout
import hashlib
import io
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tarfile
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

MAIN = runpy.run_path(str(Path(__file__).with_name("pdfium-8193-compatibility.py")))["main"]
GATE = MAIN.__globals__
from pdfium_8193_publisher import ASSETS, RELEASE_URL


class CompatibilityTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory())).resolve()
        self.runner = self.root / "temp"
        self.runner.mkdir()
        self.enterContext(patch.dict(os.environ, {
            "RUNNER_TEMP": str(self.runner), "GH_TOKEN": "mock-verifier-value",
            "GITHUB_TOKEN": "mock-other-value", "LD_LIBRARY_PATH": str(self.root),
        }, clear=True))

    def report(self, failed=None, marker=b"8193"):
        request = self.root / "request"
        request.write_bytes(marker)
        stdout, stderr = io.StringIO(), io.StringIO()
        with patch.object(sys, "argv", ["gate", "--request", str(request),
                                         "--smoke-dir", str(self.root)]), \
                redirect_stdout(stdout), redirect_stderr(stderr):
            self.assertEqual(MAIN(), int(failed is not None))
        self.assertEqual(stderr.getvalue(), "")
        self.assertEqual(len(stdout.getvalue().splitlines()), 1)
        self.assertLess(len(stdout.getvalue().encode()), GATE["MAX_REPORT_BYTES"])
        self.assertNotIn("mock-", stdout.getvalue())
        self.assertNotIn(str(self.root), stdout.getvalue())
        self.assertEqual(list(self.runner.iterdir()), [])
        report = json.loads(stdout.getvalue())
        self.assertEqual(report.get("failure_stage"), failed)
        self.assertIn("API predicate omits manual PDFium branch and V8 inputs", report["scope"])
        self.assertEqual(report["release"], "chromium/8193")
        return report

    def exercise(self, platform="linux", failure=None, fixture_digest="a" * 64):
        asset, libname, smoke_name, member = {
            "linux": ("pdfium-linux-x64.tgz", "libpdfium.so", "pdf_thumbnail_smoke", "lib/libpdfium.so"),
            "win32": ("pdfium-win-x64.tgz", "pdfium.dll", "pdf_thumbnail_smoke.exe", "bin/pdfium.dll"),
        }[platform]
        (self.root / smoke_name).write_bytes(b"synthetic smoke")
        runtime = b"synthetic native bytes"
        payload = io.BytesIO()
        with tarfile.open(fileobj=payload, mode="w:gz") as tar:
            entry = tarfile.TarInfo(member)
            if failure == "linked-native":
                entry.type, entry.linkname = tarfile.SYMTYPE, "../../outside"
                tar.addfile(entry)
            else:
                entry.size = len(runtime)
                tar.addfile(entry, io.BytesIO(runtime))
            unused = tarfile.TarInfo("../not-extracted")
            tar.addfile(unused)
        body = payload.getvalue()
        pin = (len(body), hashlib.sha256(body).hexdigest())
        calls = []

        def output(command, limit, timeout, *, cwd, env):
            self.assertEqual(cwd.parent, self.runner)
            self.assertFalse({"GH_TOKEN", "GITHUB_TOKEN", "LD_LIBRARY_PATH"} & env.keys())
            if command[0] == "curl":
                calls.append("pin")
                self.assertEqual(command[-1], RELEASE_URL + asset)
                self.assertEqual(limit, len(body))
                if failure == "size":
                    return body[:-1]
                if failure == "hash":
                    return b"x" + body[1:]
                return body
            calls.append("preview")
            library = cwd / libname
            self.assertEqual(command, [cwd / smoke_name, "--compatibility"])
            self.assertEqual(limit, GATE["MAX_SMOKE_BYTES"])
            self.assertEqual(env[GATE["RUNTIME_ENV"]], str(library))
            self.assertEqual(env["TMPDIR"], str(cwd))
            self.assertEqual(env["TEMP"], str(cwd))
            self.assertEqual(library.read_bytes(), runtime)
            self.assertFalse((self.runner / "not-extracted").exists())
            records = [("PREVIEW_PDFIUM_RUNTIME", {"path": str(library), "required": True})]
            records += [("PREVIEW_PDF_FIXTURE", {"fixture": name, "width": 256,
                          "height": height, "rgb_sha256": fixture_digest})
                        for name, height in (("nonuniform", 256), ("soft-mask", 128))]
            if failure == "wrong-library":
                other = cwd / "decoy" / libname
                other.parent.mkdir()
                other.write_bytes(runtime)
                records[0][1]["path"] = str(other)
            elif failure == "ungated":
                records[0][1]["required"] = False
            elif failure == "duplicate-runtime":
                records.append(records[0])
            elif failure == "missing-mask":
                records.pop()
            return "\n".join(f"{kind} {json.dumps(record)}" for kind, record in records).encode()

        def verify(archive, *, environ):
            calls.append("attestation")
            self.assertEqual(archive.name, asset)
            self.assertEqual(archive.read_bytes(), body)
            self.assertEqual(list(archive.parent.iterdir()), [archive])
            self.assertEqual(environ["GH_TOKEN"], "mock-verifier-value")
            if failure == "attestation":
                raise subprocess.CalledProcessError(1, "gh")

        stages = {"size": "pin", "hash": "pin", "attestation": "attestation",
                  "linked-native": "staging", "oversize-native": "staging"}
        expected_stage = stages.get(failure, "preview") if failure else None
        member_limit = len(runtime) - 1 if failure == "oversize-native" else GATE["MAX_LIBRARY_BYTES"]
        with patch.object(sys, "platform", platform), patch.dict(GATE, {
            "ASSETS": {asset: pin}, "capped_output": output, "attest": verify,
            "MAX_LIBRARY_BYTES": member_limit,
        }):
            report = self.report(expected_stage)
        self.assertEqual(calls, ["pin", "attestation", "preview"][:
                         {"pin": 1, "attestation": 2, "staging": 2}.get(expected_stage, 3)])
        if failure is None:
            self.assertEqual(report["status"], "passed")
            self.assertTrue(report["attestation"]["verified"])
            self.assertEqual(report["library"]["sha256"], hashlib.sha256(runtime).hexdigest())
            self.assertEqual(report["preview"]["fixtures"]["soft-mask"], {
                "width": 256, "height": 128, "rgb_sha256": fixture_digest,
            })
        else:
            self.assertEqual(report["status"], "failed")
            self.assertNotIn("preview", report)

    def test_request_marker_must_be_exact(self):
        report = self.report("request", marker=b"8193\n")
        self.assertEqual(report["status"], "failed")
        self.assertEqual(list(self.runner.iterdir()), [])

    def test_both_platforms_use_shared_pins_and_report_differences(self):
        self.assertIs(GATE["ASSETS"], ASSETS)  # Exact pin bytes/hashes asserted in probe tests.
        self.assertEqual({value[0] for value in GATE["PLATFORMS"].values()}, ASSETS.keys())
        self.exercise("linux", fixture_digest="a" * 64)
        self.exercise("win32", fixture_digest="b" * 64)

    def test_pin_attestation_and_safe_member_precede_preview(self):
        for failure in ("size", "hash", "attestation", "linked-native", "oversize-native"):
            with self.subTest(failure=failure):
                self.exercise(failure=failure)

    def test_exact_runtime_and_both_renders_required(self):
        for failure in ("wrong-library", "ungated", "duplicate-runtime", "missing-mask"):
            with self.subTest(failure=failure):
                self.exercise(failure=failure)

    def test_stream_bound_stops_before_persisting_or_reporting_large_output(self):
        run = GATE["capped_output"]
        argv = [sys.executable, "-c", "import sys; sys.stdout.write('x' * 4096)"]
        self.assertEqual(run(argv, 4096, 5, cwd=self.root, env=os.environ), b"x" * 4096)
        with self.assertRaisesRegex(ValueError, "exceeds bound"):
            run(argv, 4095, 5, cwd=self.root, env=os.environ)


if __name__ == "__main__":
    unittest.main()
