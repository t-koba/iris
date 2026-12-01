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


def archive_bytes(member, runtime, *, linked=False):
    payload = io.BytesIO()
    with tarfile.open(fileobj=payload, mode="w:gz") as tar:
        entry = tarfile.TarInfo(member)
        if linked:
            entry.type, entry.linkname = tarfile.SYMTYPE, "../../outside"
            tar.addfile(entry)
        else:
            entry.size = len(runtime)
            tar.addfile(entry, io.BytesIO(runtime))
        tar.addfile(tarfile.TarInfo("../not-extracted"))
    return payload.getvalue()


class CompatibilityTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory())).resolve()
        self.runner = self.root / "temp"
        self.runner.mkdir()
        self.enterContext(patch.dict(os.environ, {
            "RUNNER_TEMP": str(self.runner), "GH_TOKEN": "mock-verifier-value",
            "GITHUB_TOKEN": "mock-other-value", "LD_LIBRARY_PATH": str(self.root),
            "IRIS_PDFIUM_PROFILE": "8179", "IRIS_PDFIUM_TARBALL": str(self.root / "decoy.tgz"),
            "IRIS_PDFIUM_CACHE_DIR": str(self.root / "persistent-cache"),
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
        self.assertFalse((self.root / "persistent-cache").exists())
        report = json.loads(stdout.getvalue())
        self.assertEqual(report["schema"], 2)
        self.assertEqual(report.get("failure_stage"), failed)
        self.assertIn("API predicate omits manual PDFium branch and V8 inputs", report["scope"])
        self.assertEqual(report["release"], "chromium/8193")
        return report

    def exercise(self, platform="linux", failure=None):
        asset, libname, smoke_name, member = {
            "linux": ("pdfium-linux-x64.tgz", "libpdfium.so", "pdf_thumbnail_smoke", "lib/libpdfium.so"),
            "win32": ("pdfium-win-x64.tgz", "pdfium.dll", "pdf_thumbnail_smoke.exe", "bin/pdfium.dll"),
        }[platform]
        (self.root / smoke_name).write_bytes(b"synthetic smoke")
        runtimes = {"candidate": b"synthetic candidate", "baseline": b"synthetic baseline"}
        bodies = {role: archive_bytes(member, runtime, linked=failure == (role, "linked-native"))
                  for role, runtime in runtimes.items()}
        urls = {"candidate": RELEASE_URL + asset,
                "baseline": f"https://github.com/{GATE['REPO']}/releases/download/chromium/8138/{asset}"}
        calls = []

        def check_scratch(cwd, env):
            self.assertEqual(cwd.parent.parent, self.runner)
            self.assertFalse({"GH_TOKEN", "GITHUB_TOKEN", "LD_LIBRARY_PATH", "IRIS_PDFIUM_TARBALL"} & env.keys())
            for key in ("TMPDIR", "TMP", "TEMP"):
                self.assertEqual(env[key], str(cwd))

        def library_for(cwd):
            if platform == "linux" and cwd.name == "baseline":
                return cwd / "appdir/usr/lib/iris" / libname
            return cwd / libname

        def output(command, limit, timeout, *, cwd, env):
            work = Path(env["TMPDIR"])
            check_scratch(work, env)
            role = work.name
            fault = failure[1] if failure and failure[0] == role else None
            body = bodies[role]
            if command[0] == sys.executable:
                calls.append("baseline-resolve")
                self.assertEqual(cwd, work)
                self.assertEqual((platform, role), ("win32", "baseline"))
                self.assertEqual(command[1:], [GATE["SCRIPTS"] / "windows-ffmpeg-source.py", "pdfium"])
                self.assertEqual(limit, GATE["MAX_PIN_BYTES"])
                return json.dumps({"release": "chromium/8138", "asset": asset, "url": urls[role],
                                   "bytes": len(body), "sha256": hashlib.sha256(body).hexdigest()}).encode()
            if command[0] == "curl":
                calls.append(f"{role}-pin")
                self.assertEqual(cwd, work)
                self.assertEqual(command[-1], urls[role])
                self.assertEqual(command[command.index("--max-filesize") + 1], str(len(body)))
                self.assertEqual(limit, len(body))
                if fault == "size":
                    return body[:-1]
                if fault == "hash":
                    return b"x" + body[1:]
                return body
            calls.append(f"{role}-preview")
            library = library_for(work)
            self.assertEqual(cwd, library.parent)
            self.assertEqual(command, [work.parent / smoke_name, "--compatibility"])
            self.assertEqual(command[0].read_bytes(), b"synthetic smoke")
            self.assertEqual(limit, GATE["MAX_SMOKE_BYTES"])
            self.assertNotIn("PATH", env)
            self.assertEqual(env[GATE["RUNTIME_ENV"]], str(library))
            self.assertEqual(library.read_bytes(), runtimes[role])
            if platform == "win32":
                self.assertEqual({p.name for p in cwd.iterdir()}, {asset, libname})
            self.assertFalse((cwd.parent / "not-extracted").exists())
            records = [("PREVIEW_PDFIUM_RUNTIME", {"path": str(library), "required": True})]
            records += [("PREVIEW_PDF_FIXTURE", {"fixture": name, "width": 256, "height": height,
                          "rgb_sha256": ("b" if role == "baseline" and name == "soft-mask" else "a") * 64})
                        for name, height in (("nonuniform", 256), ("soft-mask", 128))]
            if fault == "wrong-library":
                # On the second run, even a successful load of the candidate is not evidence for the baseline.
                other = (work.parent / "candidate" if role == "baseline" else work / "decoy") / libname
                if role == "candidate":
                    other.parent.mkdir()
                    other.write_bytes(runtimes[role])
                records[0][1]["path"] = str(other)
            elif fault == "ungated":
                records[0][1]["required"] = False
            elif fault == "duplicate-runtime":
                records.append(records[0])
            elif fault == "missing-mask":
                records.pop()
            return "\n".join(f"{kind} {json.dumps(record)}" for kind, record in records).encode()

        def stage_linux(command, *, check, stdin, stdout, stderr, cwd, env):
            calls.append("baseline-fetch")
            self.assertEqual((platform, cwd.name), ("linux", "baseline"))
            check_scratch(cwd, env)
            self.assertEqual(command[:3], ["timeout", "--kill-after=5s", "60s"])
            self.assertEqual(command[-2:], [GATE["SCRIPTS"] / "fetch-pdfium-runtime.sh", cwd / "appdir"])
            self.assertTrue(check)
            self.assertEqual((stdin, stdout, stderr), (subprocess.DEVNULL,) * 3)
            self.assertEqual(env["IRIS_PDFIUM_PROFILE"], "8138")
            cache = Path(env["IRIS_PDFIUM_CACHE_DIR"])
            self.assertEqual(cache, cwd / "cache")
            cache.mkdir()
            (cache / asset).write_bytes(bodies["baseline"])
            if failure == ("baseline", "fetch"):
                raise subprocess.CalledProcessError(1, command)
            library = library_for(cwd)
            library.parent.mkdir(parents=True)
            library.write_bytes(runtimes["baseline"])
            metadata = cwd / "appdir/usr/share/doc/iris/pdfium/PROVENANCE.json"
            metadata.parent.mkdir(parents=True)
            metadata.write_text(json.dumps({"archive": {
                "asset": asset, "bytes": len(bodies["baseline"]),
                "sha256": hashlib.sha256(bodies["baseline"]).hexdigest(),
            }}))

        def verify(archive, *, environ):
            calls.append("candidate-attestation")
            self.assertEqual(archive.name, asset)
            self.assertEqual(archive.read_bytes(), bodies["candidate"])
            self.assertEqual(list(archive.parent.iterdir()), [archive])
            self.assertEqual(environ["GH_TOKEN"], "mock-verifier-value")
            if failure == ("candidate", "attestation"):
                raise subprocess.CalledProcessError(1, "gh")

        order = ["candidate-pin", "candidate-attestation", "candidate-preview"]
        order += ["baseline-fetch"] if platform == "linux" else ["baseline-resolve", "baseline-pin"]
        order += ["baseline-preview"]
        expected_stage = None
        if failure:
            role, fault = failure
            if role == "candidate":
                expected_stage, last_call = {
                    "size": ("pin", "candidate-pin"), "hash": ("pin", "candidate-pin"),
                    "attestation": ("attestation", "candidate-attestation"),
                    "linked-native": ("staging", "candidate-attestation"),
                    "oversize-native": ("staging", "candidate-attestation"),
                }.get(fault, ("preview", "candidate-preview"))
            elif fault in {"fetch", "size", "hash", "linked-native"}:
                expected_stage, last_call = "baseline-staging", order[-2]
            else:
                expected_stage, last_call = "baseline-preview", "baseline-preview"
            order = order[:order.index(last_call) + 1]
        body = bodies["candidate"]
        pin = (len(body), hashlib.sha256(body).hexdigest())
        member_limit = (len(runtimes["candidate"]) - 1 if failure == ("candidate", "oversize-native")
                        else GATE["MAX_STAGE_FILE_BYTES"])
        with (patch.object(sys, "platform", platform), patch.object(subprocess, "run", stage_linux),
              patch.dict(GATE, {"ASSETS": {asset: pin}, "capped_output": output, "attest": verify,
                                "MAX_STAGE_FILE_BYTES": member_limit})):
            report = self.report(expected_stage)
        self.assertEqual(calls, order)
        if failure:
            self.assertEqual(report["status"], "failed")
            self.assertNotIn("rgb_equal", report)
            if failure[0] == "candidate":
                self.assertNotIn("preview", report)
            return
        self.assertEqual(report["status"], "passed")
        self.assertTrue(report["attestation"]["verified"])
        self.assertEqual(report["baseline"]["release"], "chromium/8138")
        self.assertFalse(report["baseline"]["attestation_rechecked"])
        self.assertEqual(report["baseline"]["asset"], {
            "name": asset, "bytes": len(bodies["baseline"]),
            "sha256": hashlib.sha256(bodies["baseline"]).hexdigest(),
        })
        for role, evidence in (("candidate", report), ("baseline", report["baseline"])):
            self.assertEqual(evidence["library"]["sha256"], hashlib.sha256(runtimes[role]).hexdigest())
            self.assertEqual(evidence["preview"]["runtime"], {"required": True, "matched_staged_library": True})
            self.assertEqual(evidence["preview"]["fixtures"], {
                "nonuniform": {"width": 256, "height": 256, "rgb_sha256": "a" * 64},
                "soft-mask": {"width": 256, "height": 128, "rgb_sha256": ("a" if role == "candidate" else "b") * 64},
            })
        self.assertEqual(report["rgb_equal"], {"nonuniform": True, "soft-mask": False})

    def test_request_marker_must_be_exact(self):
        report = self.report("request", marker=b"8193\n")
        self.assertEqual(report["status"], "failed")
        self.assertEqual(list(self.runner.iterdir()), [])

    def test_both_platforms_use_shared_pins_and_report_differences(self):
        self.assertIs(GATE["ASSETS"], ASSETS)  # Exact pin bytes/hashes asserted in probe tests.
        self.assertEqual({value[0] for value in GATE["PLATFORMS"].values()}, ASSETS.keys())
        for platform in ("linux", "win32"):
            with self.subTest(platform=platform):
                self.exercise(platform)

    def test_pin_attestation_and_safe_member_precede_preview(self):
        for failure in ("size", "hash", "attestation", "linked-native", "oversize-native"):
            with self.subTest(failure=failure):
                self.exercise(failure=("candidate", failure))

    def test_baseline_fetch_and_safe_member_precede_baseline_preview(self):
        self.exercise("linux", failure=("baseline", "fetch"))
        for failure in ("size", "hash", "linked-native"):
            with self.subTest(failure=failure):
                self.exercise("win32", failure=("baseline", failure))

    def test_exact_runtime_and_both_renders_required(self):
        for role in ("candidate", "baseline"):
            for failure in ("wrong-library", "ungated", "duplicate-runtime", "missing-mask"):
                with self.subTest(role=role, failure=failure):
                    self.exercise(failure=(role, failure))

    def test_stream_bound_stops_before_persisting_or_reporting_large_output(self):
        run = GATE["capped_output"]
        argv = [sys.executable, "-c", "import sys; sys.stdout.write('x' * 4096)"]
        self.assertEqual(run(argv, 4096, 5, cwd=self.root, env=os.environ), b"x" * 4096)
        with self.assertRaisesRegex(ValueError, "exceeds bound"):
            run(argv, 4095, 5, cwd=self.root, env=os.environ)


if __name__ == "__main__":
    unittest.main()
