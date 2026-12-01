#!/usr/bin/env python3
"""Verify the marker, download bounds and provenance contract without network access."""

from contextlib import chdir, redirect_stderr, redirect_stdout
import hashlib
import io
import json
import os
from pathlib import Path
import runpy
import subprocess
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

MAIN = runpy.run_path(str(Path(__file__).with_name("pdfium-8193-provenance-probe.py")))["main"]
URL = "https://github.com/bblanchon/pdfium-binaries/releases/download/chromium/8193/"
LINUX, WINDOWS = "pdfium-linux-x64.tgz", "pdfium-win-x64.tgz"
PAYLOADS = {name: b"synthetic bytes, not a tar archive: " + name.encode() for name in (LINUX, WINDOWS)}
PINS = {name: (len(body), hashlib.sha256(body).hexdigest()) for name, body in PAYLOADS.items()}


class ProbeTests(unittest.TestCase):
    def setUp(self):
        base = Path(self.enterContext(TemporaryDirectory()))
        self.marker = base / "pdfium-8193-provenance-probe.request"
        self.tmp = base / "runner-temp"
        self.tmp.mkdir()
        self.enterContext(chdir(base))
        self.enterContext(patch.dict(os.environ, RUNNER_TEMP=str(self.tmp), clear=True))
        self.command = self.enterContext(patch.object(subprocess, "run"))

    def test_release_pins(self):
        self.assertEqual(MAIN.__globals__["ASSETS"], {
            LINUX: (3_959_400, "36c4e0662cd8189e43a67632dc39ed895ff80d68d51213058f17cc2d186845d3"),
            WINDOWS: (4_052_362, "7af887b8d1644395b5b2f536c67e58c8901e6cd5d3ae78b6d1aa94e6cb92017f"),
        })

    def report(self, failure=None):
        out, err = io.StringIO(), io.StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            self.assertEqual(MAIN(), int(failure is not None))
        self.assertEqual(err.getvalue(), "")
        self.assertEqual(len(out.getvalue().splitlines()), 1)
        self.assertLess(len(out.getvalue()), 512)
        self.assertEqual(list(self.tmp.iterdir()), [])
        report = json.loads(out.getvalue())
        self.assertEqual(report["status"], "passed" if failure is None else "failed")
        self.assertEqual(report.get("failure_stage"), failure)
        self.assertIn("predicate omits manual PDFium branch and V8 inputs", report["scope"])
        return report

    def test_marker_requires_exact_bytes_in_regular_non_symlink(self):
        for data in (None, b"", b"8192", b"8193\n", b"8193\0", b"8193extra", b" 8193"):
            with self.subTest(data=data):
                if data is not None:
                    self.marker.write_bytes(data)
                self.report("marker")
        self.marker.unlink()
        for make_marker in (self.marker.mkdir, lambda: os.mkfifo(self.marker)):
            make_marker()
            self.report("marker")
            self.marker.rmdir() if self.marker.is_dir() else self.marker.unlink()
        target = self.marker.with_suffix(".target")
        target.write_bytes(b"8193")
        self.marker.symlink_to(target)
        self.report("marker")
        self.command.assert_not_called()

    def exercise(self, *, error=None, stage=None, calls=4):
        self.marker.write_bytes(b"8193")
        steps = (("curl", LINUX), ("gh", LINUX), ("curl", WINDOWS), ("gh", WINDOWS))
        actual = []

        def run(argv, **kwargs):
            tool, name = steps[len(actual)]
            actual.append(tool)
            self.assertEqual(argv[0], tool)
            for stream in ("stdin", "stdout", "stderr"):
                self.assertEqual(kwargs[stream], subprocess.DEVNULL)
            self.assertTrue(kwargs["check"])
            if tool == "curl":
                path = argv[argv.index("--output") + 1]
                self.assertEqual(path.parent.parent, self.tmp)
                self.assertEqual(path.name, name)
                self.assertEqual(kwargs["timeout"], 50)
                self.assertEqual(argv, [
                    "curl", "--disable", "--fail", "--silent", "--location", "--max-redirs", "3",
                    "--proto", "=https", "--proto-redir", "=https",
                    "--connect-timeout", "10", "--max-time", "45",
                    "--max-filesize", "4100000", "--output", path, "--", URL + name,
                ])
                if name == WINDOWS and error == "curl-limit":
                    path.write_bytes(b"partial transfer")
                    raise subprocess.CalledProcessError(63, argv, stderr=b"not for logs")
                body = PAYLOADS[name]
                if name == WINDOWS and error == "wrong-size":
                    body = b"x" * 4_100_001
                if name == WINDOWS and error == "wrong-hash":
                    body = b"x" + body[1:]
                path.write_bytes(body)
            else:
                path = argv[3]
                self.assertEqual(path.parent.parent, self.tmp)
                self.assertEqual(path.name, name)
                self.assertEqual(path.read_bytes(), PAYLOADS[name])
                self.assertEqual(argv, [
                    "gh", "attestation", "verify", path,
                    "--repo", "bblanchon/pdfium-binaries",
                    "--predicate-type", "https://slsa.dev/provenance/v1",
                    "--signer-workflow", "bblanchon/pdfium-binaries/.github/workflows/build-all.yml",
                    "--source-ref", "refs/heads/master",
                    "--source-digest", "02feff9f75486f5caac18147db45087b6ffbbec6",
                ])
                self.assertEqual(kwargs["timeout"], 60)
                self.assertEqual(kwargs["cwd"], path.parent)
                for key in ("GH_CONFIG_DIR", "TMPDIR", "HOME", "XDG_CACHE_HOME"):
                    self.assertEqual(kwargs["env"][key], str(path.parent))
                (path.parent / "verifier.tmp").touch()
                if name == WINDOWS and error == "attestation":
                    raise subprocess.CalledProcessError(1, argv, stderr=b"not for logs")
                if name == WINDOWS and error == "timeout":
                    raise subprocess.TimeoutExpired(argv, kwargs["timeout"])
            return subprocess.CompletedProcess(argv, 0)

        self.command.side_effect = run
        with patch.dict(MAIN.__globals__, ASSETS=PINS):
            report = self.report(stage)
        self.assertEqual(len(actual), calls)
        self.assertEqual(report.get("failed_asset"), WINDOWS if error else None)
        self.assertEqual(report["assets"][0], dict(filename=LINUX, bytes=PINS[LINUX][0], sha256=PINS[LINUX][1], attestation_verified=True))
        size, digest = PINS[WINDOWS]
        if error == "curl-limit":
            size = digest = None
        elif error == "wrong-size":
            size, digest = 4_100_001, None
        elif error == "wrong-hash":
            digest = hashlib.sha256(b"x" + PAYLOADS[WINDOWS][1:]).hexdigest()
        self.assertEqual(report["assets"][1], dict(filename=WINDOWS, bytes=size, sha256=digest, attestation_verified=error is None))

    def test_correct_hashes_and_attestations_report_and_clean_up(self):
        self.exercise()

    def test_failures_are_closed_reported_and_cleaned_up(self):
        for error, stage, calls in (
            ("curl-limit", "download", 3), ("wrong-size", "download", 3), ("wrong-hash", "hash", 3),
            ("attestation", "attestation", 4), ("timeout", "attestation", 4),
        ):
            with self.subTest(error=error):
                self.exercise(error=error, stage=stage, calls=calls)


if __name__ == "__main__":
    unittest.main()
