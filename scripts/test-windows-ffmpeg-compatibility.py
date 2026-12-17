#!/usr/bin/env python3
"""Offline Windows candidate contracts; no real marker, Git or native tools."""
from contextlib import redirect_stderr, redirect_stdout
import importlib.util
import io
import json
import os
from pathlib import Path, PureWindowsPath
import re
import stat
import struct
import sys
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest
from unittest.mock import patch

sys.dont_write_bytecode = True
from ffmpeg_compatibility import MARKER, requested

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("gate", ROOT / "scripts/windows-ffmpeg-compatibility.py")
gate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gate)
SHA = "a" * 40
DISPATCH = dict(GITHUB_EVENT_NAME="workflow_dispatch", GITHUB_REF="refs/heads/mizu", GITHUB_SHA=SHA)


class WindowsCompatibility(unittest.TestCase):
    def invoke(self, env, *args):
        with patch.dict(os.environ, env, clear=True), patch.object(sys, "argv", [str(gate.SCRIPT), *args]), \
                redirect_stdout(io.StringIO()) as stdout:
            self.assertEqual(gate.main(), 0)
        return stdout.getvalue()

    def test_default_and_dispatch_without_marker_do_nothing(self):
        with TemporaryDirectory() as path, patch.object(gate, "ROOT", Path(path)), \
                patch.object(gate, "run") as run, patch.object(gate, "compare") as compare:
            self.assertEqual(self.invoke({}), "false\n")
            self.assertEqual(self.invoke(DISPATCH), "false\n")
            report = Path(path) / "report.json"
            with redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
                self.invoke(DISPATCH, "--report", str(report))
            self.assertFalse(report.exists())
            compare.assert_not_called()
            run.assert_not_called()

    def test_exact_marker_contract_without_creating_files(self):
        regular = SimpleNamespace(st_mode=stat.S_IFREG, st_dev=6, st_ino=5, st_file_attributes=0)
        with patch.object(os, "O_NOFOLLOW", 0, create=True), \
                patch.object(Path, "lstat", return_value=regular) as lstat, \
                patch.object(os, "open", return_value=7) as opened, \
                patch.object(os, "read", return_value=b"8.1.4") as read, \
                patch.object(os, "fstat", return_value=regular), patch.object(os, "close"):
            self.assertFalse(requested(ROOT, dict(DISPATCH, GITHUB_EVENT_NAME="push")))
            self.assertFalse(requested(ROOT, dict(DISPATCH, GITHUB_REF="refs/tags/mizu")))
            opened.assert_not_called()
            self.assertTrue(requested(ROOT, DISPATCH))
            read.assert_called_with(7, 6)
            for text in (b"8.1.4\n", b"8.1.4\r", b"8.1.3", b""):
                with self.subTest(text=text), self.assertRaises(ValueError):
                    read.return_value = text
                    requested(ROOT, DISPATCH)
            for mode, attrs in ((stat.S_IFLNK, 0), (stat.S_IFDIR, 0),
                                (stat.S_IFREG, stat.FILE_ATTRIBUTE_REPARSE_POINT)):
                with self.subTest(mode=mode, attrs=attrs), self.assertRaises(ValueError):
                    lstat.return_value = SimpleNamespace(st_mode=mode, st_file_attributes=attrs)
                    requested(ROOT, DISPATCH)
            opened.assert_called_with(ROOT / MARKER, os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) |
                                      getattr(os, "O_NONBLOCK", 0) | getattr(os, "O_BINARY", 0))

    def test_dispatch_must_match_a_committed_regular_marker(self):
        entry = b"100644 blob " + b"b" * 40 + b"\t" + MARKER.encode() + b"\0"
        with patch.dict(os.environ, DISPATCH, clear=True), patch.object(gate, "requested", return_value=True), \
                patch.object(gate, "run") as run:
            for outputs, error in (
                ([b"c" * 40], "dispatch SHA"),
                ([SHA.encode(), b""], "regular marker"),
                ([SHA.encode(), entry.replace(b"100644", b"120000")], "regular marker"),
                ([SHA.encode(), entry, b"8.1.4\n"], "regular marker"),
            ):
                with self.subTest(outputs=outputs), self.assertRaisesRegex(ValueError, error):
                    run.side_effect = outputs
                    gate.opted_in()
            run.side_effect = [SHA.encode() + b"\n", entry, b"8.1.4"]
            self.assertEqual(gate.opted_in(), SHA)
            run.assert_called_with("git", "cat-file", "blob", f"{SHA}:{MARKER}", cwd=ROOT)

    def test_production_pin_and_reusable_release_wiring_are_separate(self):
        production = gate.SOURCE["source_pin"]()
        self.assertEqual((production["version"], production["avcodec_version"]), ("8.1.3", [62, 28, 103]))
        self.assertEqual(production["sha256"], "7138d28c96d9d3e3af4ee3d8cad72741f8ffb40da90c1112235dea3ecd3178a3")
        derive, fetch = (gate.OVERLAY[key] for key in ("derive", "BASELINE_FETCH"))
        candidate_evidence = None
        for args, version in (({}, "8.1.3"), ({"source_version": "8.1.4"}, "8.1.4")):
            rewritten, evidence = derive(fetch, f"D:/scratch/ffmpeg-{version}", **args)
            self.assertIn(f'set(SOURCE_PATH "D:/scratch/ffmpeg-{version}")', rewritten)
            self.assertNotIn("vcpkg_from_github", rewritten)
            if not args:
                self.assertEqual(evidence["production_ffmpeg_version"], "8.1.3")
            else:
                candidate_evidence = evidence
        self.assertEqual(candidate_evidence["source_ffmpeg_version"], "8.1.4")
        self.assertEqual(candidate_evidence["baseline_patches_not_applied"], gate.OVERLAY["baseline_patches"]())
        self.assertIn("none are applied", candidate_evidence["patch_note"])
        report_code = gate.SCRIPT.read_text()
        self.assertIn('baseline_patches_not_applied=evidence["baseline_patches_not_applied"]', report_code)
        self.assertIn('source_version=pin["version"], applied_patches=[]', report_code)
        workflows = ROOT / ".github/workflows"
        validation, release, ci = ((workflows / name).read_text() for name in
                                   ("windows-ffmpeg-validation.yml", "release.yml", "ci.yml"))
        self.assertIn('if ($pin.version -ne "8.1.3")', validation)
        self.assertIn('"ffmpeg-8.1.3.tar.xz"', validation)
        self.assertIn("VCPKG_INSTALLED_DIR: ${{ github.workspace }}/.vcpkg-validation/installed", validation)
        self.assertIn("uses: ./.github/workflows/windows-ffmpeg-validation.yml\n    with:\n"
                      "      export_release_assets: true", release)
        self.assertIn("uses: ./.github/workflows/windows-ffmpeg-validation.yml\n    with:\n"
                      "      validate_pdfium_candidate: ${{ inputs.validate_pdfium_candidate }}", ci)
        for text in (validation, release):
            self.assertNotRegex(text, r"windows-ffmpeg-compatibility|ffmpeg-candidate\.json|ffmpeg-8\.1\.4")

    def test_workflow_only_enables_native_steps_on_exact_request(self):
        ci = (ROOT / ".github/workflows/ci.yml").read_text()
        job = ci.split("\n  windows-ffmpeg-compatibility:\n")[1].split("\n\n  ")[0]
        self.assertIn("    if: github.event_name == 'workflow_dispatch' && github.ref == 'refs/heads/mizu'\n", job)
        self.assertIn("    runs-on: windows-2022", job)
        self.assertNotIn("attestations:", job)
        jobs = job.split("\n      - ")[1:]
        self.assertIn("ref: ${{ github.sha }}", jobs[0])
        self.assertIn("persist-credentials: false", jobs[0])
        self.assertIn("$enabled = python3 scripts/windows-ffmpeg-compatibility.py", jobs[1])
        self.assertIn("if ($LASTEXITCODE -ne 0)", jobs[1])
        for step in jobs[2:]:
            self.assertIn("steps.request.outputs.enabled == 'true'", step)
        self.assertIn(f"ref: {gate.BASELINE}", jobs[2])
        self.assertIn("always()", jobs[-2])
        self.assertIn("Remove-Item -LiteralPath .vcpkg-ffmpeg-compatibility", jobs[-2])
        self.assertEqual(re.findall(r"^          path: (.+)$", jobs[-1], re.M),
                         ["${{ runner.temp }}/windows-ffmpeg-compatibility.json"])
        self.assertIn("retention-days: 3", jobs[-1])
        self.assertNotIn("needs: windows-ffmpeg-compatibility", ci)

    def test_candidate_pin_is_used_for_both_hash_and_signing_key(self):
        pin = gate.SOURCE["common"].candidate_policy()
        sha = "8155bdaf6640bfcec206d543a152832d1737a225eb64edf7d9e4f912f0f04bac"
        fingerprint = "FCF986EA15E6E293A5644F10B4322F04D67658D8"
        self.assertEqual((pin["version"], pin["avcodec_version"], pin["sha256"], pin["fingerprint"]),
                         ("8.1.4", [62, 28, 104], sha, fingerprint))
        verify = gate.SOURCE["verify_archive"]
        status = f"[GNUPG:] VALIDSIG {fingerprint} 2026-01-01 1 0 4 0 1 10 00"
        with patch.dict(verify.__globals__, {"digest": lambda _: sha}):
            self.assertTrue(verify(None, status, pin))
            with self.assertRaisesRegex(ValueError, "pinned FFmpeg signing key"):
                verify(None, status.replace(fingerprint, "A" * 40), pin)
            with self.assertRaisesRegex(ValueError, "sha256 mismatch"):
                verify(None, status)  # The verified candidate bytes are never production bytes.

    def test_import_graph_rejects_ambient_dlls(self):
        with TemporaryDirectory() as temp:
            directory = Path(temp)
            (directory / "kernel32.dll").touch()
            smoke, avcodec = "video_thumbnail_smoke.exe", "avcodec-62.dll"
            files = {name: directory / "stage" / name for name in (smoke, avcodec)}
            pe = {files[smoke]: b"    AVCODEC-62.dll\r\n    VCRUNTIME140.dll\r\n",
                  files[avcodec]: b"    KERNEL32.dll\r\n"}
            with patch.object(gate, "run", side_effect=lambda _tool, _flag, path: pe[path]):
                graph = gate.import_graph(files, (directory,))
                self.assertEqual(gate.reachable(graph, smoke), set(files))
                self.assertEqual(graph[smoke]["vcruntime140.dll"], "vc-redist")
                self.assertEqual(graph[avcodec]["kernel32.dll"], "os")
                pe[files[avcodec]] += b"    AMBIENT.dll\r\n"
                (directory / "ambient.dll").touch()
                with self.assertRaisesRegex(ValueError, "unresolved PE import.*ambient.dll"):
                    gate.import_graph(files, (directory,))

    def test_ffmpeg_inventory_rejects_extra_abi_modules(self):
        files = {f"{name}-62.dll": None for name in gate.LIBRARIES}
        files["zlib1.dll"] = None
        self.assertEqual(set(gate.ffmpeg_dlls(files)), set(gate.LIBRARIES))
        files["avcodec-61.dll"] = None
        with self.assertRaisesRegex(ValueError, "expected one versioned avcodec DLL"):
            gate.ffmpeg_dlls(files)
        del files["avcodec-61.dll"]
        for unexpected in ("libavcodec-62.dll", "libswscale-9.dll", "postproc-59.dll"):
            with self.subTest(unexpected=unexpected), self.assertRaisesRegex(ValueError, "unexpected FFmpeg DLL"):
                gate.ffmpeg_dlls({**files, unexpected: None})

    def test_video_fixture_headers(self):
        fixture = gate.ROOT / gate.FIXTURE_PATHS["mp4_mpeg4"]
        mp4 = fixture.read_bytes()
        self.assertEqual(mp4[4:8], b"ftyp")
        self.assertIn(b"mp4v", mp4)
        self.assertLess(len(mp4), gate.MAX_CLIP_BYTES)
        mpeg2 = (gate.ROOT / gate.FIXTURE_PATHS["mpeg2_avi"]).read_bytes()
        self.assertEqual((mpeg2[:4], mpeg2[8:12]), (b"RIFF", b"AVI "))
        self.assertEqual(struct.unpack_from("<I", mpeg2, 4)[0], len(mpeg2) - 8)
        self.assertEqual(struct.unpack_from("<II", mpeg2, 64), (32, 24))
        self.assertIn(b"mpg2", mpeg2)
        self.assertLess(len(mpeg2), gate.MAX_CLIP_BYTES)
        for name, (width, height) in gate.SYNTHETIC_CLIPS.items():
            if name in gate.FIXTURE_PATHS:
                continue
            with self.subTest(clip=name):
                yuv420 = name == "odd_yuv420"
                pixel_format = "yuv420p" if yuv420 else "bgr24"
                data = gate.synthetic_avi(width, height, pixel_format)
                self.assertEqual((data[:4], data[8:12]), (b"RIFF", b"AVI "))
                size = (width * height + 2 * ((width + 1) // 2) * ((height + 1) // 2)
                        if yuv420 else width * height * 3)
                handler, bpp, compression = ((b"I420", 12, int.from_bytes(b"I420", "little"))
                                             if yuv420 else (b"DIB ", 24, 0))
                header = struct.unpack_from("<4s4sIHH8I4h", data, data.index(b"strh") + 8)
                self.assertEqual(header[:2], (b"vids", handler))
                self.assertEqual(header[5:13], (0, 1, 4, 0, 4, size, 0xFFFFFFFF, 0))
                self.assertEqual(header[13:], (0, 0, width, height))
                bitmap = struct.unpack_from("<IiiHHII", data, data.index(b"strf") + 8)
                self.assertEqual(bitmap, (40, width, height, 1, bpp, compression, size))
                self.assertEqual(struct.unpack_from("<II", data, 64), (width, height))
                self.assertEqual(struct.unpack_from("<I", data, data.index(b"00db") + 4)[0], size)
                self.assertEqual(struct.unpack_from("<I", data, 4)[0], len(data) - 8)

    def test_runtime_attribution_and_configuration(self):
        root = PureWindowsPath("D:/temp")
        name, exe = "avcodec-62.dll", "video_thumbnail_smoke.exe"
        system = PureWindowsPath("C:/Windows")
        prod, candidate = root / "p", root / "c"
        files = {file: candidate / "stage" / file for file in (name, exe)}
        images = [*files.values(), system / "System32/kernel32.dll"]
        self.assertEqual(gate.attributed(images, files, (system / "System32", system), set(files)), sorted(files))
        with self.assertRaisesRegex(ValueError, "outside its stage"):
            gate.attributed([prod / "stage" / name, *images[1:]], files, (system / "System32", system), set(files))
        with self.assertRaisesRegex(ValueError, "did not load"):
            gate.attributed(images[1:], files, (system / "System32", system), set(files))

        def runtime(own, micro, extra=""):
            flags = f"--enable-shared --disable-static --prefix={own.as_posix()}/packages {extra}"
            records = {"avcodec": dict(version=[62, 28, micro], configuration=flags, license="LGPL version 2.1 or later")}
            return gate.checked_metadata(records, {"avcodec": name}, {name: "x"}, own, {"avcodec_version": [62, 28, 104]})

        self.assertEqual(runtime(prod, 104), runtime(candidate, 104))
        with self.assertRaisesRegex(ValueError, "avcodec ABI"):
            runtime(candidate, 103)
        with self.assertRaisesRegex(ValueError, "build flags"):
            runtime(candidate, 104, "--enable-gpl")

    def test_paired_result_gating_and_cleanup(self):
        for change, stage in ((None, "complete"), ("closure", "ABI, configuration and PE closure comparison"),
                              ("hash", "baseline synthetic preview comparison"),
                              ("odd hash", "odd-width BGR preview comparison"),
                              ("odd yuv hash", "complete"),
                              ("mp4 hash", "MP4/MOV demux preview comparison"),
                              ("mpeg2 hash", "MPEG-2 AVI preview comparison"), ("build", "test build"),
                              ("oversized", "report exceeds byte budget")):
            with self.subTest(change=change), TemporaryDirectory() as temp:
                output, scratch = Path(temp) / "report.json", []

                def build(own, clips, env, pin, report, kind):
                    self.assertTrue(all(not path.exists() for path in scratch))
                    scratch.append(own)
                    self.assertEqual(set(clips), set(gate.SYNTHETIC_CLIPS))
                    for name, clip in clips.items():
                        self.assertEqual(clip.parent, own.parent)
                        data = clip.read_bytes()
                        if name == "mp4_mpeg4":
                            self.assertEqual(data[4:8], b"ftyp")
                            self.assertIn(b"mp4v", data)
                        else:
                            self.assertEqual((data[:4], data[8:12]), (b"RIFF", b"AVI "))
                            self.assertEqual(struct.unpack_from("<I", data, 4)[0], len(data) - 8)
                            self.assertEqual(struct.unpack_from("<II", data, 64), gate.SYNTHETIC_CLIPS[name])
                            if name == "mpeg2_avi":
                                self.assertIn(b"mpg2", data)
                        self.assertEqual(gate.digest(clip), report["clips"][name]["sha256"])
                    self.assertEqual(pin["version"], "8.1.3" if kind == "production" else "8.1.4")
                    (own / "native-dummy").write_bytes(b"mocked native output")
                    drift = change if kind == "candidate" else None
                    if drift == "build":
                        report["stage"] = "test build"
                        raise ValueError("simulated build failure")
                    previews = {}
                    for name in gate.SYNTHETIC_CLIPS:
                        changed = ((drift == "hash" and name == "baseline") or
                                   (drift == "odd hash" and name == "odd_width") or
                                   (drift == "odd yuv hash" and name == "odd_yuv420") or
                                   (drift == "mp4 hash" and name == "mp4_mpeg4") or
                                   (drift == "mpeg2 hash" and name == "mpeg2_avi"))
                        previews[name] = dict(width=32, height=16 if name == "mp4_mpeg4" else 24, bytes=120,
                                              sha256=("z" * gate.MAX_REPORT_BYTES if drift == "oversized" else
                                                      "changed" if changed else "same"))
                    return dict(pe_imports={"exe": ["other.dll" if drift == "closure" else "codec.dll"]},
                                libraries={}, smoke=dict(loaded_from_stage={name: ["codec.dll"] for name in gate.SYNTHETIC_CLIPS},
                                                         previews=previews))

                def run(*args, **kwargs):
                    if Path(args[0]).name == "vcpkg.exe":
                        cache = Path(kwargs["env"]["X_VCPKG_REGISTRIES_CACHE"])
                        self.assertTrue(cache.is_dir())
                    return gate.BASELINE.encode()

                with patch.dict(os.environ, {"RUNNER_TEMP": temp}), patch.object(sys, "platform", "win32"), \
                        patch.object(gate, "run", side_effect=run), \
                        patch.object(gate, "build_and_smoke", side_effect=build), redirect_stdout(io.StringIO()):
                    self.assertEqual(gate.compare(output, SHA),
                                     int(change not in (None, "odd yuv hash")))
                self.assertEqual(len(scratch), 2)
                self.assertEqual(list(Path(temp).iterdir()), [output])
                self.assertLessEqual(output.stat().st_size, gate.MAX_REPORT_BYTES)
                result = json.loads(output.read_text())
                self.assertEqual(result.get("stage", result.get("error")), stage)
                self.assertEqual(result["source_sha"], SHA)
                if change == "odd yuv hash":
                    self.assertEqual(result["preview_comparison"]["odd_yuv420"], {
                        "jpeg_output_equal": False, "equality_required": False,
                    })


if __name__ == "__main__":
    unittest.main()
