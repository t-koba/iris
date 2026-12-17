#!/usr/bin/env python3
"""Offline contracts for the macOS FFmpeg point-release gate."""
from contextlib import redirect_stderr, redirect_stdout
import importlib.util
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.dont_write_bytecode = True
from ffmpeg_compatibility import MARKER

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts/macos-ffmpeg-compatibility.py"
spec = importlib.util.spec_from_file_location("gate", SCRIPT)
gate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gate)


class MacOSCompatibility(unittest.TestCase):
    sha = "a" * 40
    dispatch = dict(GITHUB_EVENT_NAME="workflow_dispatch", GITHUB_REF="refs/heads/mizu", GITHUB_SHA=sha)

    def test_default_is_noop(self):
        result = subprocess.run([sys.executable, SCRIPT], env={},
                                check=True, capture_output=True, text=True)
        self.assertEqual(result.stdout, "false\n")
        self.assertEqual(result.stderr, "")

    def test_workflow_checkout_and_upload(self):
        ci = (ROOT / ".github/workflows/ci.yml").read_text()
        job = ci.split("\n  macos-ffmpeg-compatibility:\n", 1)[1].split("\n\n  ", 1)[0]
        self.assertIn("    if: github.event_name == 'workflow_dispatch' && github.ref == 'refs/heads/mizu'\n", job)
        self.assertIn("    runs-on: macos-latest\n", job)
        steps = job.split("\n      - ")[1:]
        self.assertIn("ref: ${{ github.sha }}", steps[0])
        self.assertIn("persist-credentials: false", steps[0])
        self.assertIn("enabled=$(python3 scripts/macos-ffmpeg-compatibility.py)", steps[1])
        for step in steps[2:]:
            self.assertIn("steps.request.outputs.enabled == 'true'", step)
        self.assertIn("run: brew install pkg-config gnupg nasm cmake\n", job)
        self.assertIn('--report "$RUNNER_TEMP/macos-ffmpeg-compatibility.json"', steps[-2])
        self.assertIn("steps.compare.outcome == 'failure'", steps[-1])
        self.assertIn("!cancelled()", steps[-1])
        self.assertIn("path: ${{ runner.temp }}/macos-ffmpeg-compatibility.json", steps[-1])
        self.assertNotIn("needs: macos-ffmpeg-compatibility", ci)
        release = (ROOT / ".github/workflows/release.yml").read_text()
        self.assertNotIn("macos-ffmpeg-compatibility", release)

    def test_marker_event_ref_and_sha_gate_the_driver(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        marker, other, report = root / MARKER, root / "other", root / "report.json"
        self.enterContext(patch.object(gate, "ROOT", root))
        compare = self.enterContext(patch.object(gate, "compare", return_value=0))
        run = self.enterContext(patch.object(gate.mac, "run", return_value=self.sha))

        def invoke(env, args=()):
            with patch.dict(os.environ, env, clear=True), patch.object(sys, "argv", [str(SCRIPT), *args]), \
                    redirect_stdout(io.StringIO()) as stdout:
                self.assertEqual(gate.main(), 0)
            return stdout.getvalue()

        self.assertEqual(invoke(self.dispatch), "false\n")
        with self.assertRaisesRegex(ValueError, "candidate policy version"):
            gate.requested(root, self.dispatch, "8.1.5")
        marker.write_bytes(b"8.1.4")
        for env in ({}, dict(self.dispatch, GITHUB_EVENT_NAME="push"),
                    dict(self.dispatch, GITHUB_EVENT_NAME="pull_request"),
                    dict(self.dispatch, GITHUB_REF="refs/heads/dev"),
                    dict(self.dispatch, GITHUB_REF="refs/tags/mizu"),
                    dict(self.dispatch, GITHUB_REF="refs/heads/MIZU")):
            with self.subTest(env=env):
                self.assertEqual(invoke(env), "false\n")
                with redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
                    invoke(env, ("--report", str(report)))
        marker.write_bytes(b"8.1.4\n")
        with redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            invoke(self.dispatch)
        other.write_bytes(b"8.1.4")
        marker.unlink()
        marker.symlink_to(other)
        with redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            invoke(self.dispatch)
        run.assert_not_called()
        compare.assert_not_called()
        self.assertFalse(report.exists())

        marker.unlink()
        marker.write_bytes(b"8.1.4")
        for sha in ("", "b" * 40):
            with redirect_stderr(io.StringIO()) as stderr, self.assertRaises(SystemExit):
                invoke(dict(self.dispatch, GITHUB_SHA=sha), ("--report", str(report)))
            self.assertIn("checkout does not match dispatch SHA", stderr.getvalue())
        compare.assert_not_called()
        self.assertEqual(invoke(self.dispatch), "true\n")
        invoke(self.dispatch, ("--report", str(report)))
        run.assert_called_with("git", "-C", root, "rev-parse", "HEAD")
        compare.assert_called_once_with(report, self.sha)

    def test_paired_smokes_are_isolated_and_only_a_bounded_report_survives(self):
        names = gate.mac.POLICY["libraries"]
        for drift, stage in ((None, None), ("width", "baseline synthetic preview comparison"),
                             ("odd width", "odd-width BGR preview comparison"),
                             ("odd yuv", None), ("mp4", "MP4/MOV demux preview comparison"),
                             ("mpeg2", "MPEG-2 AVI preview comparison"),
                             ("height", "baseline synthetic preview comparison"),
                             ("bytes", "baseline synthetic preview comparison"), ("sha256", "baseline synthetic preview comparison"),
                             ("bad output", "candidate Iris video thumbnail smoke"),
                             ("ABI", "ABI and dependency closure comparison"),
                             ("closure", "ABI and dependency closure comparison"),
                             ("oversize", "report exceeds byte budget"),
                             ("build failure", "candidate FFmpeg build and verification")):
            with self.subTest(drift=drift), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary).resolve()
                output, cases, targets, smokes, generated = root / "report.json", {}, [], [], []

                def build(prefix, sdk, *, candidate):
                    self.assertFalse(prefix.exists())
                    self.assertTrue(all(not prior.parent.exists() for prior in cases))
                    self.assertEqual(sdk, root / "sdk")
                    paths = {name: prefix / "lib" / f"lib{name}.62.dylib" for name in names}
                    archive = prefix.parent / "source.tar.xz"
                    archive.write_bytes(b"temporary archive")
                    if candidate and drift == "build failure":
                        raise ValueError("test failure after writing temporary bytes")
                    (prefix.parent / "tmp").mkdir()
                    (prefix / "lib").mkdir(parents=True)
                    for path in paths.values():
                        path.write_bytes(f"{path.name}-{candidate}".encode())
                    cases[prefix] = paths, candidate

                def verify(prefix, *, candidate):
                    paths, built_candidate = cases[prefix]
                    self.assertEqual(built_candidate, candidate)
                    policy = gate.mac.common.candidate_policy() if candidate else gate.mac.POLICY
                    libraries = {p.name: gate.digest(p) for p in paths.values()}
                    runtime = [dict(library=p.name, sha256=libraries[p.name], version=
                                    [62, 29 if candidate and drift == "ABI" else 28, 103 + candidate])
                               for p in paths.values()]
                    tools = {"clang": "x" * gate.MAX_REPORT_BYTES if candidate and drift == "oversize" else "clang"}
                    manifest = dict(policy=gate.mac.manifest_policy(policy, candidate), libraries=libraries,
                                    liblzma=dict(static_archive_sha256="b" * 64), tools=tools, runtime=runtime)
                    return paths, None, manifest

                def preview(env, example):
                    prefix = Path(env["FFMPEG_DIR"])
                    self.assertIn(prefix, cases)
                    self.assertEqual(env["PKG_CONFIG_LIBDIR"], str(prefix / "lib/pkgconfig"))
                    self.assertEqual(env["CARGO_HOME"], str(prefix.parents[1] / "cargo"))
                    self.assertEqual(example, "video_thumbnail_smoke")
                    target = Path(env["CARGO_TARGET_DIR"])
                    self.assertNotIn(target, targets)
                    targets.append(target)
                    binary = target / "release/examples" / example
                    binary.parent.mkdir(parents=True)
                    binary.write_bytes(b"temporary executable")

                def closure(binary, allowed, sdk):
                    paths, candidate = next((paths, candidate) for prefix, (paths, candidate) in cases.items()
                                            if binary.is_relative_to(prefix.parent))
                    self.assertEqual(set(allowed), set(paths.values()))
                    if binary in allowed:
                        dep = "/usr/lib/libExtra.dylib" if candidate and drift == "closure" else "/usr/lib/libSystem.B.dylib"
                        return [(binary, dep, dict(system=dep))]
                    return [(binary, str(p), p) for p in paths.values()]

                def run(*args, **kwargs):
                    if args[0] == "xcrun":
                        return str(root / "sdk")
                    if args == ("cargo", "fetch", "--locked"):
                        Path(kwargs["env"]["CARGO_HOME"]).mkdir()
                        return ""
                    if args == ("pkg-config", "--variable=prefix", "libavcodec"):
                        return kwargs["env"]["FFMPEG_DIR"]
                    if args[:2] == ("cargo", "build"):
                        self.assertEqual(args[2:], ("--release", "-p", "iris-thumb-preview", "--example",
                                                    "video_thumbnail_smoke", "--locked", "--offline"))
                        preview(kwargs["env"], args[6])
                        return ""
                    if isinstance(args[0], Path) and args[0].name == "ffmpeg":
                        self.assertIn("+bitexact", args)
                        self.assertTrue(args[0].parents[2].name.startswith("production-"))
                        generated.append(args[-1])
                        args[-1].write_bytes(f"clip {args[-1].stem}".encode())
                        return ""
                    binary, clip = args
                    if clip.stem in gate.FIXTURE_PATHS:
                        self.assertEqual(clip.read_bytes(), (ROOT / gate.FIXTURE_PATHS[clip.stem]).read_bytes())
                    else:
                        self.assertIn(clip, generated)
                        self.assertEqual(clip.read_bytes(), f"clip {clip.stem}".encode())
                    self.assertEqual(binary.name, "video_thumbnail_smoke")
                    smokes.append((binary, clip))
                    variant = drift if binary.parents[3].name.startswith("candidate-") else None
                    if variant == "odd width" and clip.stem != "odd_width":
                        variant = None
                    elif variant == "odd width":
                        variant = "width"
                    if variant == "odd yuv" and clip.stem != "odd_yuv420":
                        variant = None
                    elif variant == "odd yuv":
                        variant = "sha256"
                    if variant == "mp4" and clip.stem != "mp4_mpeg4":
                        variant = None
                    elif variant == "mp4":
                        variant = "sha256"
                    if variant == "mpeg2" and clip.stem != "mpeg2_avi":
                        variant = None
                    elif variant == "mpeg2":
                        variant = "sha256"
                    if variant == "bad output":
                        return "Video smoke passed: 32x24, 123 bytes"
                    width = 33 if variant == "width" else 32
                    height = 25 if variant == "height" else 16 if clip.stem == "mp4_mpeg4" else 24
                    size = 124 if variant == "bytes" else 123
                    sha256 = ("b" if variant == "sha256" else "a") * 64
                    return f"Video smoke passed: {width}x{height}, {size} bytes, sha256={sha256}"

                with patch.object(gate.sys, "platform", "darwin"), patch.object(gate.mac, "REDACTIONS", {}), \
                        patch.dict(os.environ, RUNNER_TEMP=str(root), clear=True), \
                        patch.object(gate.mac, "run", side_effect=run), patch.object(gate.mac, "closure", side_effect=closure), \
                        patch.object(gate.mac, "build", side_effect=build), patch.object(gate.mac, "verify_prefix", side_effect=verify), \
                        redirect_stderr(io.StringIO()):
                    status = gate.compare(output, self.sha)

                self.assertEqual(status, int(stage is not None))
                self.assertEqual(list(root.iterdir()), [output])
                self.assertLessEqual(output.stat().st_size, gate.MAX_REPORT_BYTES)
                report = json.loads(output.read_bytes())
                self.assertEqual(report["status"], "failed" if stage else "passed")
                self.assertEqual(report.get("stage"), stage)
                if stage is None:
                    self.assertTrue(report["preview_comparison"]["mpeg2_avi"]["equality_required"])
                if drift == "odd yuv":
                    self.assertEqual(report["status"], "passed")
                    self.assertEqual(report["preview_comparison"]["odd_yuv420"], {
                        "jpeg_output_equal": False, "equality_required": False,
                    })
                self.assertEqual(len(generated), len(gate.SYNTHETIC_CLIPS) - len(gate.FIXTURE_PATHS))
                expected_smokes = 5 if drift == "build failure" else 6 if drift == "bad output" else 10
                self.assertEqual(len(smokes), expected_smokes)
                if drift != "oversize":
                    self.assertEqual(set(report["clips"]), set(gate.SYNTHETIC_CLIPS))
                    self.assertEqual(report["production"]["policy"]["source"]["version"], "8.1.3")
                    if "candidate" in report:
                        self.assertEqual(report["candidate"]["policy"]["source"]["version"], "8.1.4")
                self.assertEqual(gate.mac.MACOS_POLICY["source"]["version"], "8.1.3")
                self.assertEqual(gate.mac.POLICY["avcodec_version"], [62, 28, 103])


if __name__ == "__main__":
    unittest.main()
