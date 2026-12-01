#!/usr/bin/env python3
"""Exercise the probe with synthetic downloads and GPG status; no child processes."""

from contextlib import redirect_stderr, redirect_stdout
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

ROOT = Path(__file__).resolve().parents[1]
MAIN = runpy.run_path(str(ROOT / "scripts/ffmpeg-source-probe.py"))["main"]
POLICY = json.loads((ROOT / "packaging/linux/ffmpeg.json").read_text())
URL = "https://ffmpeg.org/releases/ffmpeg-8.1.4.tar.xz"
ARCHIVE = b"not a tar archive; checking authenticity must not extract it"


class ProbeTests(unittest.TestCase):
    def setUp(self):
        base = Path(self.enterContext(TemporaryDirectory()))
        self.marker = base / "ffmpeg-source-probe.request"
        self.tmp = base / "runner-temp"
        self.tmp.mkdir()
        self.enterContext(patch.dict(os.environ, RUNNER_TEMP=str(self.tmp)))
        self.run_command = self.enterContext(patch.object(subprocess, "run"))

    def test_invalid_marker_fails_before_any_commands(self):
        for data in (None, b"", b"8.1.3", b"8.1.4\n", b"8.1.4\0", b" 8.1.4"):
            with self.subTest(data=data):
                if data is not None:
                    self.marker.write_bytes(data)
                with redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as raised:
                    MAIN(["--request", str(self.marker)])
                self.assertEqual(raised.exception.code, 2)
        target = self.marker.rename(self.marker.with_suffix(".other"))
        target.write_bytes(b"8.1.4")
        self.marker.symlink_to(target)
        with redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            MAIN(["--request", str(self.marker)])
        self.run_command.assert_not_called()
        self.assertEqual(list(self.tmp.iterdir()), [])

    def exercise(self, args, fail_at=None, failure="process error"):
        files = ("source.tar.xz", "source.tar.xz.asc", "key.asc")
        urls = (URL, URL + ".asc", POLICY["key_url"])
        limits = (32 * 1024 * 1024, 64 * 1024, 64 * 1024)
        stages = ("archive download", "signature download", "key download",
                  "key import", "signature verification")
        index = 0
        home = None

        def command(argv, **kwargs):
            nonlocal index, home
            step = index
            index += 1
            self.assertTrue(kwargs["check"])
            self.assertEqual(kwargs["stderr"], subprocess.DEVNULL)
            if step < 3:
                dest = argv[argv.index("--output") + 1]
                if home is None:
                    home = dest.parent
                    self.assertEqual(home.parent, self.tmp)
                self.assertEqual(dest, home / files[step])
                self.assertEqual(argv, [
                    "curl", "--disable", "--fail", "--silent", "--location", "--max-redirs", "3",
                    "--proto", "=https", "--proto-redir", "=https",
                    "--connect-timeout", "10", "--max-time", "60",
                    "--max-filesize", str(limits[step]), "--output", dest, "--", urls[step],
                ])
                self.assertEqual(kwargs["stdout"], subprocess.DEVNULL)
                dest.write_bytes(ARCHIVE if step == 0 else b"synthetic packet")
                if failure == "oversize" and step == fail_at:
                    dest.write_bytes(b"x" * (limits[step] + 1))
            else:
                gpg = ["gpg", "--no-options", "--batch", "--no-autostart",
                       "--no-auto-key-retrieve", "--homedir", home]
                self.assertEqual(kwargs["timeout"], 15)
                if step == 3:
                    self.assertEqual(argv, [*gpg, "--import", home / files[2]])
                    self.assertEqual(kwargs["stdout"], subprocess.DEVNULL)
                    (home / "pubring.kbx").write_bytes(b"temporary keyring")
                else:
                    self.assertEqual(argv, [*gpg, "--status-fd", "1", "--verify",
                                            home / files[1], home / files[0]])
                    self.assertEqual(kwargs["stdout"], subprocess.PIPE)
                    self.assertTrue(kwargs["text"])
                    primary = "B" * 40 if failure == "wrong key" else POLICY["fingerprint"]
                    status = f"[GNUPG:] VALIDSIG {'A' * 40} 2026-12-01 1 0 4 0 1 10 00 {primary}\n"
                    if failure == "timeout":
                        raise subprocess.TimeoutExpired(argv, kwargs["timeout"])
                    if step != fail_at or failure == "wrong key":
                        return subprocess.CompletedProcess(argv, 0, stdout=status)
            if step == fail_at and failure == "process error":
                raise subprocess.CalledProcessError(1, argv, stderr=b"untrusted output")
            return subprocess.CompletedProcess(argv, 0)

        self.run_command.side_effect = command
        out, err = io.StringIO(), io.StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            self.assertEqual(MAIN(args), int(fail_at is not None))
        self.assertEqual(index, len(stages) if fail_at is None else fail_at + 1)
        self.assertEqual(err.getvalue(), "" if fail_at is None else (
            f"FFmpeg source probe failed during {stages[fail_at]}\n"
        ))
        self.assertEqual(len(out.getvalue().splitlines()), 1)
        self.assertLess(len(out.getvalue()), 512)
        report = json.loads(out.getvalue())
        self.assertEqual(report, dict(
            version="8.1.4", url=URL, signature_url=urls[1], key_url=urls[2],
            sha256=None if fail_at == 0 else hashlib.sha256(ARCHIVE).hexdigest(),
            bytes=None if fail_at == 0 else len(ARCHIVE), signature_verified=fail_at is None,
            fingerprint=POLICY["fingerprint"],
            status="passed" if fail_at is None else "failed",
            **({} if fail_at is None else {"failure_stage": stages[fail_at]}),
        ))
        self.assertEqual(list(self.tmp.iterdir()), [])

    def test_both_routes_verify_and_retain_only_the_report(self):
        self.marker.write_bytes(b"8.1.4")
        self.exercise(["--request", str(self.marker)])
        self.exercise([])

    def test_failures_report_and_clean_partial_files_and_keyring(self):
        cases = [(step, "process error") for step in range(5)]
        cases += [(0, "oversize"), (1, "oversize"), (4, "wrong key"), (4, "timeout")]
        for step, failure in cases:
            with self.subTest(step=step, failure=failure):
                self.exercise([], step, failure)


if __name__ == "__main__":
    unittest.main()
