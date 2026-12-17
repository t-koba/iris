#!/usr/bin/env python3
"""Offline unit tests for the release parity acceptance gate (no cargo/network)."""

import copy
import hashlib
import importlib.util
import json
import ntpath
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts" / "release-parity.py"
POLICY = ROOT / "scripts" / "release-parity.json"
spec = importlib.util.spec_from_file_location("release_parity", SCRIPT)
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)
sys.path.insert(0, str(ROOT / "scripts"))
from product_build_profile import load as load_product_profiles  # noqa: E402
from parity_source_compare import BASELINE_SHA, CORPUS_INPUTS  # noqa: E402

PRODUCT_PROFILES = load_product_profiles()

CANDIDATE = "b" * 40
OTHER_SHA = "c" * 40
RUN_ID = "123456789"
PIXELS = "22" * 32
CORPUS_MANIFEST = json.loads(
    (ROOT / "tests" / "preview-corpus" / "fixtures.json").read_text(encoding="utf-8"))
HARNESS_DIGEST = hashlib.sha256(
    (ROOT / "crates" / "thumb-preview" / "examples" / m.HARNESS).read_bytes()).hexdigest()
BUILD_SCRIPT_DIGEST = hashlib.sha256((ROOT / m.BUILD_SCRIPT).read_bytes()).hexdigest()
WORKTREES = {"baseline": "/tmp/iris-parity-source-baseline",
             "candidate": "/tmp/iris-parity-source-candidate"}
WINDOWS_WORKTREES = {
    "baseline": r"D:\a\_temp\iris-parity-source-baseline",
    "candidate": r"D:\a\_temp\iris-parity-source-candidate",
}


WINDOWS_LONG_ROOT = r"C:\Users\runneradmin\AppData\Local\Temp\iris-parity"
WINDOWS_SHORT_ROOT = r"C:\Users\RUNNER~1\AppData\Local\Temp\iris-parity"


def windows_root_worktrees(root):
    return {side: ntpath.join(root, side) for side in ("baseline", "candidate")}


def set_windows_attribution(report, worktrees, libraries, filename="pdfium.dll"):
    """Point each side's worktree identity and loaded library at given directories."""
    for side in ("baseline", "candidate"):
        report[side]["worktree"] = worktrees[side]
        report[side]["corpus"]["pdfium_runtime"]["path"] = ntpath.join(
            libraries[side], filename)
    return report


def report_worktree(platform, side):
    return WINDOWS_WORKTREES[side] if platform == "windows" else WORKTREES[side]


CHECKOUT = "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7"
SETUP_PYTHON = "actions/setup-python@ece7cb06caefa5fff74198d8649806c4678c61a1 # v6"
UPLOAD = "actions/upload-artifact@ea165f8d65b6e75b540449e92b4886f43607fa02 # v4"
RUST_TOOLCHAIN = "dtolnay/rust-toolchain@df2a88e9fe4098bad09cb42c3dec7187f15861fc # master"
RUST_CACHE = "Swatinem/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0 # v2"
PINNED_FFMPEG = m.pinned_ffmpeg_identity()
VCPKG_FFMPEG_FLAGS = (
    "--toolchain=msvc --enable-pic --disable-doc --enable-runtime-cpudetect "
    "--disable-autodetect --target-os=win32 --enable-w32threads --enable-d3d11va "
    "--enable-d3d12va --enable-dxva2 --enable-mediafoundation --disable-ffmpeg "
    "--disable-ffplay --disable-ffprobe --enable-avcodec --enable-avdevice "
    "--enable-avformat --enable-avfilter --enable-swresample --enable-swscale"
)


def identity(platform, revision, run_id=RUN_ID):
    platform_identity = m.PLATFORM_IDENTITY[platform]
    return dict(
        identity_schema=m.IDENTITY_SCHEMA, source_revision=revision,
        workflow_run_id=run_id, rustc="rustc 1.99.0",
        target_os=platform_identity["target_os"], target_arch="x86_64",
        runner_name="runner", runner_os=platform_identity["runner_os"],
        runner_arch="X64", runner_image_os="image", runner_image_version="1",
        cpu_model="cpu", available_parallelism=4,
        build_profile=PRODUCT_PROFILES[platform]["build_profile"],
        release_opt_level=PRODUCT_PROFILES[platform]["release_opt_level"],
        features=dict(video=True, pdf=True, raw_full=True),
        ffmpeg_runtime=dict(
            codec_version=PINNED_FFMPEG['codec_version'], format_version=618100,
            util_version=591100,
            configuration=(VCPKG_FFMPEG_FLAGS if platform == 'windows' else
                           '--prefix=/pinned/ffmpeg --libdir=/pinned/ffmpeg/lib '
                           + PINNED_FFMPEG['configuration']),
            license=PINNED_FFMPEG['license']),
        cargo_lock_sha256="11" * 32,
    )


def output():
    return dict(format="jpeg", width=128, height=128, bytes=2113,
                source="FullDecode", decoded_rgb_sha256=PIXELS)


def fixture_pin(filename, sha256, size_bytes):
    return dict(filename=filename, sha256=sha256, size_bytes=size_bytes)


def corpus_fixtures():
    """Correctness records for every input in the verifier's pinned manifest."""
    return [dict(fixture_pin(entry["filename"], entry["sha256"], entry["size"]),
                 output=output())
            for entry in CORPUS_MANIFEST["files"]]


def j2k_fixture():
    return dict(fixture_pin(m.FIXTURE, m.FIXTURE_SHA256, m.FIXTURE_SIZE),
                output=output())


def timing(operation, platform, revision, median, run_id=RUN_ID, warmups=2, samples=None,
           input_pin=None, deltas=None):
    samples = m.SAMPLES_PER_SIDE if samples is None else samples
    input_pin = input_pin or fixture_pin(m.FIXTURE, m.FIXTURE_SHA256, m.FIXTURE_SIZE)
    deltas = [0] * samples if deltas is None else list(deltas)
    assert len(deltas) == samples
    samples_ns = [median + delta for delta in deltas]
    if len(samples_ns) == m.SAMPLES_PER_SIDE:
        round_medians = [m.percentile(sorted(samples_ns[index * m.BLOCK_SAMPLES:(index + 1) * m.BLOCK_SAMPLES]), 50)
                         for index in range(m.ROUNDS)]
    else:
        round_medians = [median] * m.ROUNDS
    return dict(
        record="iris.preview_latency.v1", operation=operation,
        uses_ffmpeg=operation.startswith("video::"),
        input=copy.deepcopy(input_pin),
        output=output(), identity=identity(platform, revision, run_id),
        timing=dict(unit="nanoseconds", warmup_iterations=warmups, sample_count=samples,
                    rounds=m.ROUNDS, samples_ns=samples_ns,
                    round_medians_ns=list(round_medians),
                    **m.timing_statistics(samples_ns, 'test')),
    )


def deltas_for_round_medians(medians, base):
    """Convert absolute round medians into per-sample deltas around base."""
    samples = [value for median in medians for value in [median] * m.BLOCK_SAMPLES]
    assert len(samples) == m.SAMPLES_PER_SIDE
    return [value - base for value in samples]


def pdfium_filename(platform):
    return "libpdfium.so" if platform == "linux" else "pdfium.dll"


def section(platform, revision, operations, median, run_id=RUN_ID, warmups=2, samples=None,
            worktree=None, deltas=None):
    corpus = set(operations) == set(m.PREVIEW_OPERATIONS)
    fixtures = corpus_fixtures() if corpus else [j2k_fixture()]
    pins = {f['filename']: fixture_pin(f['filename'], f['sha256'], f['size_bytes'])
            for f in fixtures}
    result = dict(
        correctness=dict(record="iris.preview_correctness.v1", passed=True,
                         fixtures=fixtures,
                         identity=identity(platform, revision, run_id)),
        timings=[timing(op, platform, revision, median, run_id, warmups, samples,
                        pins[CORPUS_INPUTS.get(op, m.FIXTURE)], deltas) for op in operations],
    )
    for item in result['timings']:
        item['paired_sampler_for'] = item['operation']
    # macOS renders PDFs through CoreGraphics; the smoke emits no PDFium line.
    if platform != "macos":
        name = pdfium_filename(platform)
        if platform == "windows":
            directory = worktree or r"D:\opt\pdfium"
            path = ntpath.join(directory, name)
        else:
            path = str(Path(worktree or "/opt/pdfium") / name)
        result["pdfium_runtime"] = dict(path=path, required=True)
    return result


def resummarize(report):
    paired, paired_j2k, unpaired = m.pairing_plan(report["baseline"], report["candidate"])
    report.update(paired_latency=paired, paired_j2k=paired_j2k, unpaired=unpaired)
    return report


def make_report(platform, candidate=CANDIDATE, baseline=m.BASELINE_SHA, run_id=RUN_ID,
                baseline_median=100, candidate_median=90,
                baseline_deltas=None, candidate_deltas=None):
    operations = list(CORPUS_INPUTS)
    report = dict(
        schema="iris.parity_source_compare.v1",
        parity_claim=m.PARITY_CLAIM,
        source_revision=dict(baseline=baseline, candidate=candidate),
        harness_sha256=HARNESS_DIGEST,
        corpus_harness_sha256=hashlib.sha256((ROOT / m.EXAMPLES / m.CORPUS_HARNESS).read_bytes()).hexdigest(),
        build_script_sha256=BUILD_SCRIPT_DIGEST,
        fixture_pin=dict(filename=m.FIXTURE, sha256=m.FIXTURE_SHA256,
                         size_bytes=m.FIXTURE_SIZE),
        baseline=section(platform, baseline, operations, baseline_median, run_id,
                         worktree=report_worktree(platform, "baseline"),
                         deltas=baseline_deltas),
        candidate=section(platform, candidate, operations, candidate_median, run_id,
                          worktree=report_worktree(platform, "candidate"),
                          deltas=candidate_deltas),
        measurement_rounds=m.measurement_rounds(),
    )
    report["baseline_j2k"] = section(platform, baseline, [m.J2K_OPERATION],
                                    baseline_median, run_id,
                                    worktree=report_worktree(platform, "baseline"),
                                    deltas=baseline_deltas)
    report["candidate_j2k"] = section(platform, candidate, [m.J2K_OPERATION],
                                     candidate_median, run_id,
                                     worktree=report_worktree(platform, "candidate"),
                                     deltas=candidate_deltas)
    # pairing_plan() expects corpus and J2K under each source revision.
    report["baseline"] = dict(worktree=report_worktree(platform, "baseline"),
                              corpus=report["baseline"], j2k=report.pop("baseline_j2k"))
    report["candidate"] = dict(worktree=report_worktree(platform, "candidate"),
                               corpus=report["candidate"], j2k=report.pop("candidate_j2k"))
    return resummarize(report)


class ReleaseParityTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="iris-release-parity-test-")
        self.addCleanup(temporary.cleanup)
        self.work = Path(temporary.name)
        self.repo = self.work / "repo"
        examples = self.repo / "crates" / "thumb-preview" / "examples"
        examples.mkdir(parents=True)
        for name in (m.HARNESS, m.CORPUS_HARNESS):
            shutil.copyfile(ROOT / m.EXAMPLES / name, examples / name)
        script = self.repo / m.BUILD_SCRIPT
        script.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(ROOT / m.BUILD_SCRIPT, script)
        self.reports = {platform: make_report(platform) for platform in m.PLATFORMS}
        for platform, report in self.reports.items():
            self.save(platform, report)

    def save(self, platform, report):
        self.reports[platform] = report
        path = self.work / f"{platform}.json"
        path.write_text(json.dumps(report, indent=2, sort_keys=True) + "\n",
                        encoding="utf-8")
        return path

    def gate(self, expected=CANDIDATE, policy=POLICY, reports=None):
        paths = [str(self.save(platform, self.reports[platform]))
                 for platform in (reports or m.PLATFORMS)]
        command = [sys.executable, str(SCRIPT), "--repo", str(self.repo),
                   "--expected-sha", expected, "--policy", str(policy)] + paths
        return subprocess.run(command, capture_output=True, text=True, check=False)

    def assert_rejected(self, **kwargs):
        result = self.gate(**kwargs)
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertTrue(result.stderr.strip(), "failure must explain itself on stderr")
        return result

    def validate(self, platform, expected=CANDIDATE, policy=POLICY):
        """Run validate_report directly on one saved report and return outcomes."""
        report = self.reports[platform]
        path = str(self.work / f"{platform}.json")
        loaded_policy = json.loads(Path(policy).read_text(encoding="utf-8"))
        pinned = m.pinned_ffmpeg_identity()
        harness_digests = {
            "harness_sha256": HARNESS_DIGEST,
            "corpus_harness_sha256": hashlib.sha256(
                (ROOT / m.EXAMPLES / m.CORPUS_HARNESS).read_bytes()).hexdigest(),
        }
        return m.validate_report(report, path, platform, expected,
                                 harness_digests, BUILD_SCRIPT_DIGEST,
                                 loaded_policy, set(), pinned,
                                 PRODUCT_PROFILES[platform])

    def test_accepts_three_valid_reports(self):
        result = self.gate()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("linux, macos and windows", result.stdout)

    def test_rejects_unstaged_or_wrong_pdfium_attribution(self):
        original = copy.deepcopy(self.reports["linux"])
        filename = pdfium_filename("linux")

        def mutate(report, kind):
            if kind == "missing":
                for side in ("baseline", "candidate"):
                    report[side]["corpus"].pop("pdfium_runtime", None)
            elif kind == "wrong_directory":
                for side in ("baseline", "candidate"):
                    report[side]["corpus"]["pdfium_runtime"]["path"] = (
                        f"/opt/wrong/{filename}")
            elif kind == "wrong_filename":
                report["candidate"]["corpus"]["pdfium_runtime"]["path"] = (
                    "/tmp/iris-parity-source-candidate/pdfium.dll")
            elif kind == "not_required":
                report["candidate"]["corpus"]["pdfium_runtime"]["required"] = False
            else:
                report["candidate"].pop("worktree")

        for kind in ("missing", "wrong_directory", "wrong_filename", "not_required",
                     "missing_worktree"):
            with self.subTest(kind=kind):
                report = copy.deepcopy(original)
                mutate(report, kind)
                self.save("linux", report)
                self.assert_rejected()

    def test_report_path_parts_uses_producing_platform_syntax(self):
        self.assertEqual(m.report_path_parts(r"C:\a\work\PDFIUM.DLL", "windows"),
                         (r"c:\a\work", "pdfium.dll"))
        self.assertEqual(m.report_path_parts(r"D:/a/work/pdfium.dll"),
                         (r"d:\a\work", "pdfium.dll"))
        self.assertEqual(m.report_path_parts(r"\\?\D:\a\work\pdfium.dll"),
                         (r"d:\a\work", "pdfium.dll"))
        self.assertEqual(m.report_path_parts(r"\\server\share\work\pdfium.dll"),
                         (r"\\server\share\work", "pdfium.dll"))
        self.assertEqual(m.report_path_parts("/opt/dir/libpdfium.so", "linux"),
                         ("/opt/dir", "libpdfium.so"))
        self.assertEqual(m.report_path_parts("/opt/dir/libpdfium.so"),
                         ("/opt/dir", "libpdfium.so"))
        for value in ("", "  ", None, 17):
            with self.subTest(value=value), self.assertRaises(ValueError):
                m.report_path_parts(value)

    def test_accepts_windows_drive_and_extended_length_paths(self):
        report = copy.deepcopy(self.reports["windows"])
        for side in ("baseline", "candidate"):
            worktree = report[side]["worktree"]
            self.assertTrue(worktree.startswith("D:"))
            self.assertTrue(report[side]["corpus"]["pdfium_runtime"]["path"].startswith("D:"))
            report[side]["corpus"]["pdfium_runtime"]["path"] = (
                "\\\\?\\" + worktree + "\\pdfium.dll")
        self.save("windows", report)
        result = self.gate()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_rejects_wrong_windows_worktree_pdfium_attribution(self):
        report = copy.deepcopy(self.reports["windows"])
        wrong = r"D:\a\_temp\wrong"
        for side in ("baseline", "candidate"):
            report[side]["corpus"]["pdfium_runtime"]["path"] = ntpath.join(
                wrong, "pdfium.dll")
        self.save("windows", report)
        result = self.assert_rejected()
        self.assertIn("PDFium path is not the staged worktree library", result.stderr)

    def test_accepts_canonical_windows_long_paths(self):
        report = copy.deepcopy(self.reports["windows"])
        worktrees = windows_root_worktrees(WINDOWS_LONG_ROOT)
        self.save("windows", set_windows_attribution(report, worktrees, worktrees))
        result = self.gate()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_rejects_windows_short_name_alias_in_offline_report(self):
        """The offline verifier cannot resolve 8.3 aliases; only the producer can."""
        original = copy.deepcopy(self.reports["windows"])
        long_worktrees = windows_root_worktrees(WINDOWS_LONG_ROOT)
        short_worktrees = windows_root_worktrees(WINDOWS_SHORT_ROOT)
        for kind, worktrees, libraries in (
                ("short_library", long_worktrees, short_worktrees),
                ("short_worktree", short_worktrees, long_worktrees)):
            with self.subTest(kind=kind):
                report = copy.deepcopy(original)
                self.save("windows", set_windows_attribution(
                    report, worktrees, libraries))
                result = self.assert_rejected()
                self.assertIn("PDFium path is not the staged worktree library",
                              result.stderr)

    def test_rejects_windows_paths_that_are_not_the_same_worktree(self):
        original = copy.deepcopy(self.reports["windows"])
        worktrees = windows_root_worktrees(WINDOWS_LONG_ROOT)
        roots = {
            "different_drive": r"D:\Users\RUNNER~1\AppData\Local\Temp\iris-parity",
            "different_temp_name": r"C:\Users\RUNNER~1\AppData\Local\Other\iris-parity",
            "extra_component": r"C:\Users\RUNNER~1\AppData\Local\Temp\extra\iris-parity",
        }
        for kind, root in roots.items():
            with self.subTest(kind=kind):
                report = copy.deepcopy(original)
                self.save("windows", set_windows_attribution(
                    report, worktrees, windows_root_worktrees(root)))
                result = self.assert_rejected()
                self.assertIn("PDFium path is not the staged worktree library",
                              result.stderr)
        with self.subTest(kind="different_final_directory"):
            report = copy.deepcopy(original)
            libraries = {side: ntpath.join(WINDOWS_SHORT_ROOT, "wrong")
                         for side in ("baseline", "candidate")}
            self.save("windows", set_windows_attribution(report, worktrees, libraries))
            result = self.assert_rejected()
            self.assertIn("PDFium path is not the staged worktree library",
                          result.stderr)

    def test_rejects_windows_drive_relative_pdfium_attribution(self):
        original = copy.deepcopy(self.reports["windows"])
        long_root = WINDOWS_LONG_ROOT.replace("C:\\", "C:", 1)
        short_root = WINDOWS_SHORT_ROOT.replace("C:\\", "C:", 1)
        for kind, worktrees, libraries in (
                ("relative_library", windows_root_worktrees(WINDOWS_LONG_ROOT),
                 windows_root_worktrees(short_root)),
                ("relative_worktree", windows_root_worktrees(long_root),
                 windows_root_worktrees(WINDOWS_SHORT_ROOT))):
            with self.subTest(kind=kind):
                report = copy.deepcopy(original)
                self.save("windows", set_windows_attribution(report, worktrees, libraries))
                result = self.assert_rejected()
                self.assertIn("PDFium path is not the staged worktree library",
                              result.stderr)

    def test_rejects_wrong_windows_filename_with_short_name_ancestor(self):
        report = copy.deepcopy(self.reports["windows"])
        self.save("windows", set_windows_attribution(
            report, windows_root_worktrees(WINDOWS_LONG_ROOT),
            windows_root_worktrees(WINDOWS_SHORT_ROOT), filename="pdfium64.dll"))
        result = self.assert_rejected()
        self.assertIn("pdfium runtime mismatch", result.stderr)

    def test_posix_pdfium_attribution_stays_case_sensitive(self):
        original = copy.deepcopy(self.reports["linux"])
        for kind, worktree in (
                ("different_case", "/Tmp/iris-parity-source-baseline"),
                ("short_name_alias", "/tmp/iris-parity-source-b~1")):
            with self.subTest(kind=kind):
                report = copy.deepcopy(original)
                report["baseline"]["worktree"] = worktree
                self.save("linux", report)
                result = self.assert_rejected()
                self.assertIn("PDFium path is not the staged worktree library",
                              result.stderr)

    def test_rejects_posix_library_name_in_windows_report(self):
        report = copy.deepcopy(self.reports["windows"])
        for side in ("baseline", "candidate"):
            runtime = report[side]["corpus"]["pdfium_runtime"]
            runtime["path"] = runtime["path"].replace("pdfium.dll", "libpdfium.so")
        self.save("windows", report)
        result = self.assert_rejected()
        self.assertIn("pdfium runtime mismatch", result.stderr)

    def test_fixture_complete_reports_fit_the_report_budget(self):
        budget = json.loads(POLICY.read_text(encoding="utf-8"))["max_report_bytes"]
        for report in self.reports.values():
            for side in ("baseline", "candidate"):
                self.assertEqual(len(report[side]["corpus"]["correctness"]["fixtures"]),
                                 len(CORPUS_MANIFEST["files"]))
        for platform, report in self.reports.items():
            payload = json.dumps(report, indent=2, sort_keys=True) + "\n"
            self.assertLessEqual(len(payload.encode("utf-8")), budget, platform)

    def test_accepts_pinned_baseline_shape_with_shared_corpus_harness(self):
        source_spec = importlib.util.spec_from_file_location(
            "parity_source_compare", ROOT / "scripts" / "parity_source_compare.py")
        source = importlib.util.module_from_spec(source_spec)
        source_spec.loader.exec_module(source)
        self.assertIn(source.CORPUS_HARNESS, source.STAGED_EXAMPLES)
        for platform in m.PLATFORMS:
            self.save(platform, make_report(platform, baseline=m.BASELINE_SHA))
        result = self.gate()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("linux, macos and windows", result.stdout)

    def test_accepts_pinned_ffmpeg_runtime_from_policy(self):
        pin = m.pinned_ffmpeg_identity()
        self.assertEqual(pin['codec_version'], (62 << 16) | (28 << 8) | 104)
        self.assertEqual(pin['license'], 'LGPL version 2.1 or later')
        self.assertIn('--disable-gpl', pin['configuration'])
        result = self.gate()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_accepts_pinned_vcpkg_flags_on_windows(self):
        """The pinned Windows port uses different flags, but the same ABI and license."""
        self.assertIn('--toolchain=msvc', VCPKG_FFMPEG_FLAGS)
        self.assertNotIn(PINNED_FFMPEG['configuration'], VCPKG_FFMPEG_FLAGS)
        result = self.gate()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_rejects_posix_flags_on_windows(self):
        report = copy.deepcopy(self.reports['windows'])
        for side in ('baseline', 'candidate'):
            for record in [report[side]['corpus']['correctness'],
                           *report[side]['corpus']['timings']]:
                record['identity']['ffmpeg_runtime']['configuration'] = (
                    PINNED_FFMPEG['configuration'])
        self.save('windows', report)
        result = self.assert_rejected()
        self.assertIn('pinned vcpkg FFmpeg flags mismatch', result.stderr)

    def test_rejects_forbidden_vcpkg_flags_on_windows(self):
        report = copy.deepcopy(self.reports['windows'])
        for side in ('baseline', 'candidate'):
            for record in [report[side]['corpus']['correctness'],
                           *report[side]['corpus']['timings']]:
                record['identity']['ffmpeg_runtime']['configuration'] += ' --enable-gpl'
        self.save('windows', report)
        result = self.assert_rejected()
        self.assertIn('pinned vcpkg FFmpeg flags mismatch', result.stderr)

    def test_rejects_system_ffmpeg_runtime_on_both_sides(self):
        """A matching pair is still invalid when neither side uses the pin."""
        for field, value in (
            ('codec_version', 618100),
            ('configuration', '--enable-shared --disable-gpl --enable-zlib'),
            ('license', 'GPL version 3 or later'),
        ):
            with self.subTest(field=field):
                report = copy.deepcopy(self.reports['linux'])
                for side in ('baseline', 'candidate'):
                    for record in [report[side]['corpus']['correctness'],
                                   *report[side]['corpus']['timings']]:
                        record['identity']['ffmpeg_runtime'][field] = value
                self.save('linux', report)
                result = self.assert_rejected()
                self.assertIn('pinned FFmpeg', result.stderr)

    def test_rejects_ffmpeg_runtime_drift_on_one_side(self):
        for field, value in (
            ('codec_version', PINNED_FFMPEG['codec_version'] + 1),
            ('configuration', PINNED_FFMPEG['configuration'] + ' --enable-gpl'),
            ('license', 'LGPL version 3 or later'),
        ):
            with self.subTest(field=field):
                report = copy.deepcopy(self.reports['linux'])
                for record in [report['candidate']['corpus']['correctness'],
                               *report['candidate']['corpus']['timings']]:
                    record['identity']['ffmpeg_runtime'][field] = value
                self.save('linux', report)
                self.assert_rejected()

    def test_rejects_ffmpeg_runtime_drift_in_timing_only(self):
        report = copy.deepcopy(self.reports['linux'])
        for side in ('baseline', 'candidate'):
            for record in report[side]['corpus']['timings']:
                if record['uses_ffmpeg']:
                    record['identity']['ffmpeg_runtime']['configuration'] += ' --enable-gpl'
        self.save('linux', report)
        result = self.assert_rejected()
        self.assertIn('pinned FFmpeg configuration mismatch', result.stderr)

    def test_rejects_missing_ffmpeg_runtime_identity(self):
        report = copy.deepcopy(self.reports['linux'])
        for side in ('baseline', 'candidate'):
            for record in report[side]['corpus']['timings']:
                if record['uses_ffmpeg']:
                    record['identity']['ffmpeg_runtime'].pop('configuration')
        self.save('linux', report)
        result = self.assert_rejected()
        self.assertIn('FFmpeg configuration', result.stderr)

    def test_rejects_wrong_candidate_sha(self):
        report = copy.deepcopy(self.reports["linux"])
        report["source_revision"]["candidate"] = OTHER_SHA
        self.save("linux", report)
        self.assert_rejected()
        self.save("linux", make_report("linux"))
        self.assert_rejected(expected=OTHER_SHA)

    def test_rejects_missing_pdfium_attribution_on_native_platforms(self):
        for platform in ("linux", "windows"):
            with self.subTest(platform=platform):
                report = copy.deepcopy(self.reports[platform])
                report["baseline"]["corpus"].pop("pdfium_runtime", None)
                self.save(platform, report)
                self.assert_rejected()
                self.save(platform, make_report(platform))
        report = copy.deepcopy(self.reports["linux"])
        report["candidate"]["corpus"]["pdfium_runtime"] = dict(path="  ", required=True)
        self.save("linux", report)
        self.assert_rejected()
        self.save("linux", make_report("linux"))

    def test_rejects_pdfium_attribution_removed_from_both_sides(self):
        for platform in ("linux", "windows"):
            with self.subTest(platform=platform):
                report = copy.deepcopy(self.reports[platform])
                for side in ("baseline", "candidate"):
                    report[side]["corpus"].pop("pdfium_runtime", None)
                paired, paired_j2k, unpaired = m.pairing_plan(
                    report["baseline"], report["candidate"])
                self.assertEqual(unpaired, [])
                report["paired_latency"] = paired
                report["paired_j2k"] = paired_j2k
                report["unpaired"] = unpaired
                self.save(platform, report)
                result = self.assert_rejected()
                self.assertIn(
                    "baseline corpus has no loaded PDFium library attribution",
                    result.stderr)
                self.save(platform, make_report(platform))

    def test_accepts_macos_without_pdfium_attribution(self):
        report = self.reports["macos"]
        self.assertNotIn("pdfium_runtime", report["baseline"]["corpus"])
        self.assertNotIn("pdfium_runtime", report["candidate"]["corpus"])
        result = self.gate()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_rejects_wrong_baseline(self):
        report = copy.deepcopy(self.reports["linux"])
        report["source_revision"]["baseline"] = OTHER_SHA
        self.save("linux", report)
        self.assert_rejected()

    def test_rejects_stale_and_oversized_reports(self):
        stale = copy.deepcopy(self.reports["linux"])
        stale["schema"] = "iris.parity_source_compare.v0"
        self.save("linux", stale)
        self.assert_rejected()
        oversized = copy.deepcopy(self.reports["linux"])
        oversized["limits"] = "x" * 300000
        self.save("linux", oversized)
        self.assert_rejected()

    def test_rejects_missing_platform(self):
        self.assert_rejected(reports=("linux", "macos"))

    def test_rejects_unpaired_section(self):
        report = copy.deepcopy(self.reports["linux"])
        report["unpaired"] = [dict(section="corpus", reason="simulated")]
        self.save("linux", report)
        self.assert_rejected()
        legacy = copy.deepcopy(self.reports["linux"])
        legacy["baseline"]["corpus"]["correctness"]["identity"]["identity_schema"] = \
            "iris.preview_identity.v1"
        self.save("linux", resummarize(legacy))
        self.assert_rejected()

    def test_cancels_shared_constant_slope_drift(self):
        """Opposite-order pairs cancel a shared constant-slope timing profile."""
        baseline_medians = [100, 115, 120, 135, 140, 155, 160, 175,
                            180, 195, 200, 215, 220, 235, 240, 255]
        candidate_medians = [105, 110, 125, 130, 145, 150, 165, 170,
                             185, 190, 205, 210, 225, 230, 245, 250]
        baseline_deltas = deltas_for_round_medians(baseline_medians, 100)
        candidate_deltas = deltas_for_round_medians(candidate_medians, 100)
        report = make_report("linux", baseline_median=100, candidate_median=100,
                             baseline_deltas=baseline_deltas,
                             candidate_deltas=candidate_deltas)
        pair = report["paired_latency"][0]
        self.assertEqual(pair["round_deltas_ns"], [5, -5] * (m.ROUNDS // 2))
        self.assertEqual(pair["balanced_delta_sums_ns"], [0] * (m.ROUNDS // 2))
        self.save("linux", report)
        result = self.gate()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_rejects_consistent_ten_percent_regression_with_noisy_rounds(self):
        """A consistent ~10% slowdown fails even with a noisy round or two."""
        candidate_medians = [110] * 14 + [108] * 2
        candidate_samples = [value for median in candidate_medians
                             for value in [median] * m.BLOCK_SAMPLES]
        candidate_deltas = [value - 110 for value in candidate_samples]
        report = make_report("linux", baseline_median=100, candidate_median=110,
                             baseline_deltas=[0] * m.SAMPLES_PER_SIDE,
                             candidate_deltas=candidate_deltas)
        pair = report["paired_latency"][0]
        self.assertEqual(pair["round_deltas_ns"], [10] * 14 + [8] * 2)
        self.assertEqual(pair["balanced_delta_sums_ns"],
                         [20] * (m.ROUNDS // 2 - 1) + [16])
        self.save("linux", report)
        result = self.assert_rejected()
        self.assertIn("demonstrated slowdown", result.stderr)

    def test_reports_inconclusive_balanced_bound_despite_small_mean(self):
        """Equivalence needs the upper bound inside the margin, not a small mean.

        Replaces test_pooled_median_alone_does_not_gate: the old zero-null
        significance form accepted this profile (mean 3.75ns with t = 1.0 below
        the cutoff) even though one balanced estimate is 30ns. The equivalence
        bound (mean 3.75ns + t_critical * 3.75ns se = 18.550ns) exceeds the 2ns
        margin with the lower bound at or below it, so the gate reports
        inconclusive timing (equivalence not demonstrated, no demonstrated
        slowdown) and still accepts with exit code 0.
        """
        baseline_medians = [100] * m.ROUNDS
        candidate_medians = [130, 70] * 7 + [130, 130]
        baseline_deltas = [0] * m.SAMPLES_PER_SIDE
        candidate_samples = [value for median in candidate_medians
                             for value in [median] * m.BLOCK_SAMPLES]
        candidate_deltas = [value - 100 for value in candidate_samples]
        report = make_report("linux", baseline_median=100, candidate_median=100,
                             baseline_deltas=baseline_deltas,
                             candidate_deltas=candidate_deltas)
        pair = report["paired_latency"][0]
        self.assertEqual(pair["candidate_minus_baseline_ns"], 30)
        self.assertEqual(pair["balanced_delta_sums_ns"], [0] * 7 + [60])
        effect, upper, _ = m.equivalence_upper_bound_ns(
            pair["balanced_delta_sums_ns"],
            json.loads(POLICY.read_text(encoding="utf-8"))["t_critical_df7"])
        self.assertAlmostEqual(effect, 3.75)
        self.assertAlmostEqual(upper, 3.75 + 3.94668386632081 * 3.75, places=3)
        self.assertGreater(upper, 2.0)
        self.save("linux", report)
        result = self.gate()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("inconclusive timing", result.stdout)
        self.assertIn("equivalence NOT demonstrated", result.stdout)
        outcomes = self.validate("linux")
        self.assertTrue(outcomes)
        corpus = [o for o in outcomes if o["section"] == "corpus"]
        self.assertTrue(corpus)
        for outcome in corpus:
            self.assertEqual(outcome["section"], "corpus")
            self.assertIn("operation", outcome)
            for key in ("effect_ns", "lower_bound_ns", "upper_bound_ns",
                        "margin_ns", "sd_ns", "label"):
                self.assertIn(key, outcome)
            self.assertGreater(outcome["upper_bound_ns"], outcome["margin_ns"])
            self.assertLessEqual(outcome["lower_bound_ns"], outcome["margin_ns"])


    def test_accepts_curved_drift_residual_below_the_effect_floor(self):
        """This particular curved profile leaves only a 5ns residual below the floor."""
        baseline_medians = [1000, 2000, 3000, 4000, 5000, 6000, 7000, 8000,
                            9000, 10000, 11000, 12000, 13000, 14000, 15000, 16000]
        candidate_medians = [1498, 1512, 3478, 3532, 5458, 5552, 7438, 7572,
                             9418, 9592, 11398, 11612, 13378, 13632, 15358, 15652]
        baseline_deltas = deltas_for_round_medians(baseline_medians, 1000)
        candidate_deltas = deltas_for_round_medians(candidate_medians, 1000)
        report = make_report("linux", baseline_median=1000, candidate_median=1000,
                             baseline_deltas=baseline_deltas,
                             candidate_deltas=candidate_deltas)
        pair = report["paired_latency"][0]
        self.assertEqual(pair["round_deltas_ns"],
                         [498, -488, 478, -468, 458, -448, 438, -428,
                          418, -408, 398, -388, 378, -368, 358, -348])
        self.assertEqual(pair["balanced_delta_sums_ns"], [10] * (m.ROUNDS // 2))
        self.save("linux", report)
        result = self.gate()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_curved_shared_profile_can_trip_gate_above_effect_floor(self):
        """Curved shared drift can exceed the margin with no assigned treatment effect."""
        # B/C,C/B rounds from a monotone shared timing profile. Opposite order
        # leaves the same curvature residual in every pair: (400-50)/2 = 175ns.
        baseline_medians = [1000, 1550, 1600, 2150, 2200, 2750, 2800, 3350,
                            3400, 3950, 4000, 4550, 4600, 5150, 5200, 5750]
        candidate_medians = [1400, 1500, 2000, 2100, 2600, 2700, 3200, 3300,
                             3800, 3900, 4400, 4500, 5000, 5100, 5600, 5700]
        baseline_deltas = deltas_for_round_medians(baseline_medians, 1000)
        candidate_deltas = deltas_for_round_medians(candidate_medians, 1000)
        report = make_report("linux", baseline_median=1000, candidate_median=1000,
                             baseline_deltas=baseline_deltas,
                             candidate_deltas=candidate_deltas)
        pair = report["paired_latency"][0]
        self.assertEqual(pair["round_deltas_ns"],
                         [400, -50] * (m.ROUNDS // 2))
        self.assertEqual(pair["balanced_delta_sums_ns"], [350] * (m.ROUNDS // 2))
        # Pooled baseline median of this drifting profile is 3350ns, so the
        # absolute margin is 0.02 * 3350 = 67ns; the zero-variance bound (175ns)
        # exceeds it with the lower bound above it, so it is a demonstrated
        # slowdown.
        self.save("linux", report)
        result = self.assert_rejected()
        self.assertIn("demonstrated slowdown", result.stderr)
        self.assertIn("effect 175.000ns", result.stderr)
        self.assertIn("lower bound 175.000ns", result.stderr)
        self.assertIn("margin 67.000ns", result.stderr)

    def test_accepts_sub_two_percent_zero_variance_shift(self):
        """Uniform 100->101ns (1ns, 1%) has zero variance and passes inside the margin."""
        report = make_report("linux", baseline_median=100, candidate_median=101,
                             baseline_deltas=[0] * m.SAMPLES_PER_SIDE,
                             candidate_deltas=[0] * m.SAMPLES_PER_SIDE)
        pair = report["paired_latency"][0]
        self.assertEqual(pair["round_deltas_ns"], [1] * m.ROUNDS)
        self.assertEqual(pair["balanced_delta_sums_ns"], [2] * (m.ROUNDS // 2))
        self.save("linux", report)
        result = self.gate()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_rejects_consistent_ten_percent_zero_variance_regression(self):
        """Uniform 100->110ns (10ns, 10%) exceeds the 2% margin and still fails."""
        report = make_report("linux", baseline_median=100, candidate_median=110,
                             baseline_deltas=[0] * m.SAMPLES_PER_SIDE,
                             candidate_deltas=[0] * m.SAMPLES_PER_SIDE)
        pair = report["paired_latency"][0]
        self.assertEqual(pair["round_deltas_ns"], [10] * m.ROUNDS)
        self.assertEqual(pair["balanced_delta_sums_ns"], [20] * (m.ROUNDS // 2))
        self.save("linux", report)
        result = self.assert_rejected()
        self.assertIn("demonstrated slowdown", result.stderr)

    def test_reports_inconclusive_auditor_fixture_every_round_above_margin(self):
        """Auditor seq987: baseline 100ns every round; candidate 103ns x15, 157ns x1.

        Every paired round exceeds the 2% margin (deltas 3ns x15, 57ns x1) and
        the balanced mean is +6.375ns, yet the old zero-null t form accepted it
        (t = 1.889 < 3.947 because variance lowered t). The equivalence upper
        bound (6.375ns + t_critical * 3.375ns se = 19.695ns) exceeds the 2ns
        margin while the lower bound stays at or below it, so the gate reports
        inconclusive timing (equivalence not demonstrated, no demonstrated
        slowdown) and still accepts with exit code 0.
        """
        baseline_medians = [100] * m.ROUNDS
        candidate_medians = [103] * 15 + [157]
        baseline_deltas = [0] * m.SAMPLES_PER_SIDE
        candidate_samples = [value for median in candidate_medians
                             for value in [median] * m.BLOCK_SAMPLES]
        candidate_deltas = [value - 103 for value in candidate_samples]
        report = make_report("linux", baseline_median=100, candidate_median=103,
                             baseline_deltas=baseline_deltas,
                             candidate_deltas=candidate_deltas)
        pair = report["paired_latency"][0]
        self.assertEqual(pair["round_deltas_ns"], [3] * 15 + [57])
        self.assertEqual(pair["balanced_delta_sums_ns"], [6] * 7 + [60])
        effect, upper, _ = m.equivalence_upper_bound_ns(
            pair["balanced_delta_sums_ns"],
            json.loads(POLICY.read_text(encoding="utf-8"))["t_critical_df7"])
        self.assertAlmostEqual(effect, 6.375)
        self.assertAlmostEqual(upper, 6.375 + 3.94668386632081 * 3.375, places=3)
        self.save("linux", report)
        result = self.gate()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("inconclusive timing", result.stdout)
        self.assertIn("equivalence NOT demonstrated", result.stdout)
        outcomes = self.validate("linux")
        self.assertTrue(outcomes)
        for outcome in outcomes:
            self.assertGreater(outcome["upper_bound_ns"], outcome["margin_ns"])
            self.assertLessEqual(outcome["lower_bound_ns"], outcome["margin_ns"])

    def test_accepts_tight_true_parity_control(self):
        """Identical medians with no variance demonstrate equivalence and pass."""
        report = make_report("linux", baseline_median=100, candidate_median=100,
                             baseline_deltas=[0] * m.SAMPLES_PER_SIDE,
                             candidate_deltas=[0] * m.SAMPLES_PER_SIDE)
        pair = report["paired_latency"][0]
        self.assertEqual(pair["round_deltas_ns"], [0] * m.ROUNDS)
        self.assertEqual(pair["balanced_delta_sums_ns"], [0] * (m.ROUNDS // 2))
        effect, upper, _ = m.equivalence_upper_bound_ns(
            pair["balanced_delta_sums_ns"],
            json.loads(POLICY.read_text(encoding="utf-8"))["t_critical_df7"])
        self.assertAlmostEqual(effect, 0.0)
        self.assertAlmostEqual(upper, 0.0)
        self.save("linux", report)
        result = self.gate()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_rejects_aa_control_report_as_gate_evidence(self):
        """A same-build A/A control report is diagnostic and never gate evidence."""
        report = make_report("linux")
        report["diagnostic_control"] = m.AA_CONTROL_MARKER
        report["gate_eligible"] = False
        self.save("linux", report)
        result = self.assert_rejected()
        self.assertIn("diagnostic control", result.stderr)

    def test_rejects_harness_override_report_as_gate_evidence(self):
        """A harness-override report is diagnostic even when its staged
        harness digest matches the candidate (override pinned to candidate)."""
        report = make_report("linux")
        report["harness_revision"] = "b" * 40
        self.save("linux", report)
        result = self.assert_rejected()
        self.assertIn("harness-override", result.stderr)

    def test_aa_positive_control_detects_known_slowdown(self):
        """A known +5% candidate delay fails the gate; identical series pass the bound."""
        policy = json.loads(POLICY.read_text(encoding="utf-8"))
        delayed = make_report("linux", baseline_median=100000, candidate_median=105000)
        pair = delayed["paired_latency"][0]
        self.assertEqual(pair["round_deltas_ns"], [5000] * m.ROUNDS)
        effect, upper, deviation = m.equivalence_upper_bound_ns(
            pair["balanced_delta_sums_ns"], policy["t_critical_df7"])
        self.assertAlmostEqual(effect, 5000.0)
        self.assertAlmostEqual(upper, 5000.0)
        self.assertAlmostEqual(deviation, 0.0)
        self.assertGreater(upper, policy["min_relative_effect"] * 100000)
        self.save("linux", delayed)
        result = self.assert_rejected()
        self.assertIn("demonstrated slowdown", result.stderr)
        identical = make_report("linux", baseline_median=100000, candidate_median=100000)
        same = identical["paired_latency"][0]
        effect, upper, _ = m.equivalence_upper_bound_ns(
            same["balanced_delta_sums_ns"], policy["t_critical_df7"])
        self.assertAlmostEqual(effect, 0.0)
        self.assertAlmostEqual(upper, 0.0)
        self.save("linux", identical)
        result = self.gate()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_aa_summary_computes_bounds_without_gating(self):
        """The diagnostic summary reports bounds for A/A controls without raising."""
        policy = json.loads(POLICY.read_text(encoding="utf-8"))
        report = make_report("linux", baseline_median=100000, candidate_median=100000)
        report["diagnostic_control"] = m.AA_CONTROL_MARKER
        report["gate_eligible"] = False
        summary = m.aa_control_summary(report, policy)
        self.assertEqual(len(summary), len(report["paired_latency"]) + 1)
        for entry in summary:
            self.assertTrue(entry["within_margin"])
            self.assertAlmostEqual(entry["effect_ns"], 0.0)
            self.assertAlmostEqual(entry["upper_bound_ns"], 0.0)
            self.assertAlmostEqual(entry["margin_ns"],
                                   policy["min_relative_effect"] * entry["baseline_median_ns"])
        with self.assertRaises(ValueError):
            m.aa_control_summary(make_report("linux"), policy)

    def test_aa_summary_reports_inconclusive_without_gating(self):
        """A near-margin high-variance A/A profile is reported, not raised or passed."""
        policy = json.loads(POLICY.read_text(encoding="utf-8"))
        noisy = make_report("linux", baseline_median=100, candidate_median=100,
                            candidate_deltas=deltas_for_round_medians([100] * 15 + [108], 100))
        pair = noisy["paired_latency"][0]
        self.assertEqual(pair["balanced_delta_sums_ns"], [0] * 7 + [8])
        self.save("linux", noisy)
        result = self.gate()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("inconclusive timing", result.stdout)
        self.assertIn("equivalence NOT demonstrated", result.stdout)
        noisy["diagnostic_control"] = m.AA_CONTROL_MARKER
        noisy["gate_eligible"] = False
        summary = m.aa_control_summary(noisy, policy)
        self.assertTrue(summary)
        for entry in summary:
            self.assertFalse(entry["within_margin"])
            self.assertGreater(entry["upper_bound_ns"], entry["margin_ns"])

    def test_aa_summary_requires_complete_operation_set_and_count(self):
        """Partial A/A runs fail closed instead of reporting calibration bounds."""
        policy = json.loads(POLICY.read_text(encoding="utf-8"))
        def aa_report():
            report = make_report("linux", baseline_median=100000,
                                 candidate_median=100000)
            report["diagnostic_control"] = m.AA_CONTROL_MARKER
            report["gate_eligible"] = False
            return report
        missing = aa_report()
        missing["paired_latency"] = missing["paired_latency"][:-1]
        with self.assertRaisesRegex(ValueError, "operation set"):
            m.aa_control_summary(missing, policy)
        short = aa_report()
        short["paired_latency"][0]["balanced_delta_sums_ns"] = [0, 0]
        with self.assertRaisesRegex(ValueError, "balanced estimate count"):
            m.aa_control_summary(short, policy)
        wrong_j2k = aa_report()
        wrong_j2k["paired_j2k"]["operation"] = "image_generic::extract_image_thumbnail"
        with self.assertRaisesRegex(ValueError, "J2K operation"):
            m.aa_control_summary(wrong_j2k, policy)

    def test_rejects_positive_control_as_gate_evidence(self):
        """A positive-control report is diagnostic-only, never gate evidence."""
        report = make_report("linux", baseline_median=100000,
                             candidate_median=105000)
        report["diagnostic_control"] = m.POSITIVE_CONTROL_MARKER
        report["gate_eligible"] = False
        self.save("linux", report)
        result = self.assert_rejected()
        self.assertIn("diagnostic control", result.stderr)
        with self.assertRaises(ValueError):
            m.aa_control_summary(report, json.loads(POLICY.read_text()))

    def test_positive_control_summary_detects_injected_slowdown(self):
        """Positive control with a known slowdown passes the detection check."""
        policy = json.loads(POLICY.read_text(encoding="utf-8"))
        report = make_report("linux", baseline_median=100000,
                             candidate_median=100000 + 3000000)
        report["diagnostic_control"] = m.POSITIVE_CONTROL_MARKER
        report["gate_eligible"] = False
        summary = m.positive_control_summary(report, policy)
        self.assertEqual(len(summary), len(report["paired_latency"]) + 1)
        for entry in summary:
            self.assertTrue(entry["detected"])
            self.assertFalse(entry["within_margin"])
            self.assertGreater(entry["effect_ns"], 0)
            self.assertGreater(entry["upper_bound_ns"], entry["margin_ns"])
            self.assertGreater(entry["lower_bound_ns"], entry["margin_ns"])
        # The same report must never satisfy the gate.
        self.save("linux", report)
        result = self.assert_rejected()
        self.assertIn("diagnostic control", result.stderr)

    def test_positive_control_summary_rejects_undetected_slowdown(self):
        """A positive-control marker without a slowdown fails closed."""
        policy = json.loads(POLICY.read_text(encoding="utf-8"))
        report = make_report("linux", baseline_median=100000,
                             candidate_median=100000)
        report["diagnostic_control"] = m.POSITIVE_CONTROL_MARKER
        report["gate_eligible"] = False
        with self.assertRaisesRegex(ValueError, "not detected"):
            m.positive_control_summary(report, policy)
        with self.assertRaises(ValueError):
            m.positive_control_summary(make_report("linux"), policy)

    def _positive_report(self, balanced, baseline_median, delta):
        report = make_report("linux", baseline_median=baseline_median,
                             candidate_median=baseline_median + delta)
        report["diagnostic_control"] = m.POSITIVE_CONTROL_MARKER
        report["gate_eligible"] = False
        for pair in report["paired_latency"] + [report["paired_j2k"]]:
            pair["balanced_delta_sums_ns"] = list(balanced)
            pair["baseline_median_ns"] = baseline_median
            pair["candidate_minus_baseline_ns"] = delta
        return report

    def test_positive_control_summary_rejects_noise_only_upper_crossing(self):
        """Effect +1 ns, sd ~57k ns, margin 20000 ns: upper crosses, lower does not.

        Detection requires the directional lower bound above the margin, so
        high variance alone must remain inconclusive.
        """
        policy = json.loads(POLICY.read_text(encoding="utf-8"))
        balanced = [106906, -106900] * 4
        _effect, upper, _sd = m.equivalence_upper_bound_ns(
            balanced, policy["t_critical_df7"])
        self.assertGreater(upper, 20000)
        report = self._positive_report(balanced, baseline_median=1000000, delta=1)
        with self.assertRaisesRegex(ValueError, "not detected"):
            m.positive_control_summary(report, policy)

    def test_positive_control_summary_detects_near_margin_slowdown(self):
        """Effect modestly above the margin with zero dispersion detects."""
        policy = json.loads(POLICY.read_text(encoding="utf-8"))
        report = self._positive_report([6000] * 8, baseline_median=100000,
                                       delta=3000)
        summary = m.positive_control_summary(report, policy)
        for entry in summary:
            self.assertTrue(entry["detected"])
            self.assertEqual(entry["lower_bound_ns"], 3000.0)
            self.assertEqual(entry["margin_ns"], 2000.0)

    def test_positive_control_summary_near_margin_wide_dispersion_inconclusive(self):
        """Same near-margin effect with wide dispersion does not detect."""
        policy = json.loads(POLICY.read_text(encoding="utf-8"))
        report = self._positive_report([30000, -10000] * 4,
                                       baseline_median=100000, delta=5000)
        with self.assertRaisesRegex(ValueError, "not detected"):
            m.positive_control_summary(report, policy)

    def test_positive_control_outcomes_report_inconclusive_without_raising(self):
        """Inconclusive measurement returns detected=False; summary still raises."""
        policy = json.loads(POLICY.read_text(encoding="utf-8"))
        report = self._positive_report([30000, -10000] * 4,
                                       baseline_median=100000, delta=5000)
        outcomes = m.positive_control_outcomes(report, policy)
        self.assertTrue(outcomes)
        for outcome in outcomes:
            self.assertIs(outcome["detected"], False)
            self.assertLessEqual(outcome["lower_bound_ns"],
                                 outcome["margin_ns"])
        with self.assertRaisesRegex(ValueError, "not detected"):
            m.positive_control_summary(report, policy)

    def test_positive_control_outcomes_match_summary_on_success(self):
        """Detected outcomes agree with the summary fields on success."""
        policy = json.loads(POLICY.read_text(encoding="utf-8"))
        report = self._positive_report([6000] * 8, baseline_median=100000,
                                       delta=3000)
        outcomes = m.positive_control_outcomes(report, policy)
        summary = m.positive_control_summary(report, policy)
        self.assertEqual(len(outcomes), len(summary))
        for outcome, entry in zip(outcomes, summary):
            self.assertIs(outcome["detected"], True)
            for key, value in entry.items():
                self.assertEqual(outcome[key], value)
        for entry in summary:
            self.assertTrue(entry["detected"])
            self.assertEqual(entry["lower_bound_ns"], 3000.0)
            self.assertEqual(entry["margin_ns"], 2000.0)

    def test_positive_outcomes_require_complete_operation_set_and_count(self):
        """Partial/short positive controls fail closed; complete ones unchanged.

        Deleting operations or shortening balanced estimates to two must not
        exit as detected with the df=7 multiplier (auditor seq1044).
        """
        policy = json.loads(POLICY.read_text(encoding="utf-8"))
        def detected_report():
            return self._positive_report([6000] * 8, baseline_median=100000,
                                         delta=3000)
        missing = detected_report()
        missing["paired_latency"] = missing["paired_latency"][:1]
        with self.assertRaisesRegex(ValueError, "operation set"):
            m.positive_control_outcomes(missing, policy)
        duplicate = detected_report()
        duplicate["paired_latency"][1]["operation"] = (
            duplicate["paired_latency"][0]["operation"])
        with self.assertRaisesRegex(ValueError, "operation set"):
            m.positive_control_outcomes(duplicate, policy)
        j2k_in_corpus = detected_report()
        j2k_in_corpus["paired_latency"][0]["operation"] = m.J2K_OPERATION
        with self.assertRaisesRegex(ValueError, "operation set"):
            m.positive_control_outcomes(j2k_in_corpus, policy)
        short = detected_report()
        for pair in short["paired_latency"] + [short["paired_j2k"]]:
            pair["balanced_delta_sums_ns"] = [12000, 12000]
        with self.assertRaisesRegex(ValueError, "balanced estimate count"):
            m.positive_control_outcomes(short, policy)
        with self.assertRaisesRegex(ValueError, "balanced estimate count"):
            m.positive_control_summary(short, policy)

    def test_release_policy_thresholds_unchanged(self):
        """Gate thresholds, margins and operation family stay pinned."""
        policy = json.loads(POLICY.read_text(encoding="utf-8"))
        self.assertEqual(policy["alpha"], 0.05)
        self.assertEqual(policy["significance_family_size"], 18)
        self.assertEqual(policy["min_relative_effect"], 0.02)
        self.assertEqual(policy["warmups"], 2)
        self.assertEqual(policy["samples"], 240)
        self.assertEqual(policy["rounds"], 16)
        self.assertEqual(set(policy["required_operations"]),
                         set(m.PREVIEW_OPERATIONS))
        self.assertEqual(policy["required_features"],
                         dict(video=True, pdf=True, raw_full=True))
        self.assertAlmostEqual(policy["t_critical_df7"], 3.94668386632081)

    def test_reports_inconclusive_high_variance_near_margin(self):
        """A near-margin mean with a wide bound is inconclusive and accepted.

        Balanced sums [0]*7 + [8] give mean 0.5ns (inside the 2ns margin) but
        sd 1.414ns, so the upper bound (0.5ns + t_critical * 0.5ns se = 2.473ns)
        exceeds the margin while the lower bound stays below it. The gate
        reports inconclusive timing (equivalence not demonstrated, no
        demonstrated slowdown) and still accepts with exit code 0.
        """
        baseline_medians = [100] * m.ROUNDS
        candidate_medians = [100] * 15 + [108]
        baseline_deltas = [0] * m.SAMPLES_PER_SIDE
        candidate_samples = [value for median in candidate_medians
                             for value in [median] * m.BLOCK_SAMPLES]
        candidate_deltas = [value - 100 for value in candidate_samples]
        report = make_report("linux", baseline_median=100, candidate_median=100,
                             baseline_deltas=baseline_deltas,
                             candidate_deltas=candidate_deltas)
        pair = report["paired_latency"][0]
        self.assertEqual(pair["round_deltas_ns"], [0] * 15 + [8])
        self.assertEqual(pair["balanced_delta_sums_ns"], [0] * 7 + [8])
        effect, upper, _ = m.equivalence_upper_bound_ns(
            pair["balanced_delta_sums_ns"],
            json.loads(POLICY.read_text(encoding="utf-8"))["t_critical_df7"])
        self.assertAlmostEqual(effect, 0.5)
        self.assertAlmostEqual(upper, 0.5 + 3.94668386632081 * 0.5, places=3)
        self.save("linux", report)
        result = self.gate()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("inconclusive timing", result.stdout)
        self.assertIn("equivalence NOT demonstrated", result.stdout)
        outcomes = self.validate("linux")
        self.assertTrue(outcomes)
        for outcome in outcomes:
            self.assertGreater(outcome["upper_bound_ns"], outcome["margin_ns"])
            self.assertLessEqual(outcome["lower_bound_ns"], outcome["margin_ns"])

    def test_gate_distinguishes_demonstrated_slowdown_from_inconclusive(self):
        """Detected slowdowns raise; wide-bound small effects report inconclusive."""
        policy = json.loads(POLICY.read_text(encoding="utf-8"))
        # Detected: zero-variance +10ns on a 100ns baseline exceeds the 2ns margin
        # with the lower bound above it.
        detected = make_report("linux", baseline_median=100, candidate_median=110,
                               baseline_deltas=[0] * m.SAMPLES_PER_SIDE,
                               candidate_deltas=[0] * m.SAMPLES_PER_SIDE)
        self.save("linux", detected)
        with self.assertRaisesRegex(ValueError, "demonstrated slowdown"):
            self.validate("linux")
        result = self.gate()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("demonstrated slowdown", result.stderr)
        # Inconclusive: wide dispersion, small effect, upper above margin.
        inconclusive = make_report(
            "linux", baseline_median=100, candidate_median=100,
            baseline_deltas=[0] * m.SAMPLES_PER_SIDE,
            candidate_deltas=deltas_for_round_medians([100] * 15 + [108], 100))
        self.save("linux", inconclusive)
        outcomes = self.validate("linux")
        self.assertTrue(outcomes)
        for outcome in outcomes:
            self.assertEqual(set(outcome),
                             {"section", "operation", "effect_ns", "lower_bound_ns",
                              "upper_bound_ns", "margin_ns", "sd_ns", "label"})
            self.assertGreater(outcome["upper_bound_ns"], outcome["margin_ns"])
            self.assertLessEqual(outcome["lower_bound_ns"], outcome["margin_ns"])
        result = self.gate()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("inconclusive timing", result.stdout)
        self.assertIn("equivalence NOT demonstrated", result.stdout)
        self.assertIn("no demonstrated slowdown", result.stdout)

    def test_rejects_tampered_min_relative_effect_policy(self):
        """A policy with changed min_relative_effect is rejected."""
        raw = json.loads(POLICY.read_text(encoding="utf-8"))
        for value in (0.01, 0.03, 0.0, 0.0200001, "0.02", None, True):
            with self.subTest(value=value):
                changed = copy.deepcopy(raw)
                changed["min_relative_effect"] = value
                path = self.work / "policy.json"
                path.write_text(json.dumps(changed), encoding="utf-8")
                self.assert_rejected(policy=path)
        changed = copy.deepcopy(raw)
        del changed["min_relative_effect"]
        path = self.work / "policy.json"
        path.write_text(json.dumps(changed), encoding="utf-8")
        self.assert_rejected(policy=path)

    def test_samples_help_text_says_240(self):
        """The paired budget is 240 samples per side, not 48."""
        source = (ROOT / "scripts" / "parity_source_compare.py").read_text(
            encoding="utf-8")
        self.assertIn("fixed at 240 by the paired budget", source)
        self.assertNotIn("fixed at 48 by the paired budget", source)


    def test_rejects_false_correctness_on_both_sides(self):
        """Agreed failure on both sides cannot pass the consumer boundary."""
        for name in ("corpus", "j2k"):
            with self.subTest(section=name):
                report = copy.deepcopy(self.reports["linux"])
                for side in ("baseline", "candidate"):
                    report[side][name]["correctness"]["passed"] = False
                self.save("linux", resummarize(report))
                result = self.assert_rejected()
                self.assertIn("correctness.passed must be true", result.stderr)

    def test_rejects_single_sided_correctness_failure(self):
        """A failed extraction on one side cannot pass even if the other passes."""
        report = copy.deepcopy(self.reports["linux"])
        report["candidate"]["corpus"]["correctness"]["passed"] = False
        self.save("linux", resummarize(report))
        result = self.assert_rejected()
        self.assertIn("correctness.passed must be true", result.stderr)

    def test_rejects_disabled_default_features_on_both_sides(self):
        """Agreed non-default features cannot satisfy default-feature coverage."""
        for value in (dict(video=False, pdf=True, raw_full=True),
                      dict(video=True, pdf=False, raw_full=True),
                      dict(video=True, pdf=True, raw_full=False),
                      dict(video=False, pdf=False, raw_full=False)):
            with self.subTest(value=value):
                report = copy.deepcopy(self.reports["linux"])
                for side in ("baseline", "candidate"):
                    for name in ("corpus", "j2k"):
                        for record in [report[side][name]["correctness"],
                                       *report[side][name]["timings"]]:
                            record["identity"]["features"] = dict(value)
                self.save("linux", resummarize(report))
                result = self.assert_rejected()
                self.assertIn("default features are not enabled", result.stderr)

    def test_rejects_tampered_required_features_policy(self):
        """A policy with changed required_features is rejected."""
        raw = json.loads(POLICY.read_text(encoding="utf-8"))
        for value in (dict(video=False, pdf=True, raw_full=True),
                      dict(video=True, pdf=True, raw_full=True, extra=True),
                      {"video": True, "pdf": True}, "features", None, True):
            with self.subTest(value=value):
                changed = copy.deepcopy(raw)
                changed["required_features"] = value
                path = self.work / "policy.json"
                path.write_text(json.dumps(changed), encoding="utf-8")
                self.assert_rejected(policy=path)
        changed = copy.deepcopy(raw)
        del changed["required_features"]
        path = self.work / "policy.json"
        path.write_text(json.dumps(changed), encoding="utf-8")
        self.assert_rejected(policy=path)

    def test_rejects_unknown_status_verdict_and_result_fields(self):
        """Report-only unknown verdicts never satisfy the release gate."""
        original = copy.deepcopy(self.reports["linux"])
        for key in ("status", "verdict", "result"):
            for value in ("unknown", "unavailable", "UNKNOWN", "pending", None, 0):
                with self.subTest(key=key, value=value):
                    report = copy.deepcopy(original)
                    report[key] = value
                    self.save("linux", report)
                    result = self.assert_rejected()
                    self.assertIn(key, result.stderr)
        report = copy.deepcopy(original)
        report["status"] = "passed"
        self.save("linux", report)
        result = self.gate()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.save("linux", original)

    def test_rejects_unknown_runtime_markers(self):
        """Unknown runtime identity stays unknown and blocks release."""
        for key, bad in (("cpu_model", "unknown"), ("cpu_model", "Unavailable"),
                         ("cpu_model", "  UNKNOWN  "), ("cpu_model", None),
                         ("cpu_model", ""), ("rustc", "unknown"),
                         ("runner_name", "unavailable"),
                         ("available_parallelism", None),
                         ("available_parallelism", 0),
                         ("available_parallelism", "unknown")):
            with self.subTest(key=key, bad=bad):
                report = copy.deepcopy(self.reports["linux"])
                for side in ("baseline", "candidate"):
                    for name in ("corpus", "j2k"):
                        for record in [report[side][name]["correctness"],
                                       *report[side][name]["timings"]]:
                            record["identity"][key] = bad
                self.save("linux", resummarize(report))
                result = self.assert_rejected()
                self.assertTrue("unknown" in result.stderr
                                or key in result.stderr, result.stderr)

    def test_rejects_j2k_timing_output_mismatch_on_both_sides(self):
        """Agreed J2K timing output must equal the validated correctness output."""
        report = copy.deepcopy(self.reports["linux"])
        for side in ("baseline", "candidate"):
            report[side]["j2k"]["timings"][0]["output"]["width"] = 999
        self.save("linux", resummarize(report))
        result = self.assert_rejected()
        self.assertIn("J2K child", result.stderr)

    def test_rejects_empty_corpus_fixture_coverage_on_both_sides(self):
        report = copy.deepcopy(self.reports["linux"])
        for side in ("baseline", "candidate"):
            report[side]["corpus"]["correctness"]["fixtures"] = []
        self.save("linux", resummarize(report))
        result = self.assert_rejected()
        self.assertIn("fixture coverage", result.stderr)

    def test_rejects_wrong_pinned_fixture_on_both_sides(self):
        for name in ("corpus", "j2k"):
            for field, value in (("sha256", "00" * 32), ("size_bytes", 1)):
                with self.subTest(section=name, field=field):
                    report = copy.deepcopy(self.reports["linux"])
                    for side in ("baseline", "candidate"):
                        report[side][name]["correctness"]["fixtures"][0][field] = value
                    self.save("linux", resummarize(report))
                    result = self.assert_rejected()
                    self.assertIn("fixture pin mismatch", result.stderr)

    def test_rejects_unpinned_timing_input_on_both_sides(self):
        report = copy.deepcopy(self.reports['linux'])
        for side in ('baseline', 'candidate'):
            for record in report[side]['corpus']['timings']:
                record['input'] = fixture_pin('unpinned.bin', '11' * 32, 1)
        self.save('linux', resummarize(report))
        result = self.assert_rejected()
        self.assertIn('timing input is not a pinned input', result.stderr)

    def test_rejects_tampered_paired_summary(self):
        report = copy.deepcopy(self.reports["linux"])
        report["paired_latency"][0]["candidate_minus_baseline_ns"] += 1
        self.save("linux", report)
        result = self.assert_rejected()
        self.assertIn("tampered", result.stderr)

    def test_rejects_wrong_platform_identity(self):
        report = copy.deepcopy(self.reports["macos"])
        for side in ("baseline", "candidate"):
            report[side]["corpus"]["timings"][0]["identity"].update(
                target_os="linux", runner_os="Linux")
        self.save("macos", report)
        result = self.assert_rejected()
        self.assertIn("platform identity mismatch", result.stderr)

    def test_rejects_differing_workflow_run_id(self):
        report = copy.deepcopy(self.reports["windows"])
        report["baseline"]["j2k"]["correctness"]["identity"]["workflow_run_id"] = "999"
        self.save("windows", report)
        result = self.assert_rejected()
        self.assertIn("different workflow runs", result.stderr)

    def test_rejects_missing_operation(self):
        report = copy.deepcopy(self.reports["linux"])
        for side in ("baseline", "candidate"):
            report[side]["corpus"]["timings"] = [
                item for item in report[side]["corpus"]["timings"]
                if item["operation"] != "pdf::extract_pdf_thumbnail"]
        self.save("linux", resummarize(report))
        result = self.assert_rejected()
        self.assertIn("operation set mismatch", result.stderr)

    def test_rejects_invalid_compiled_build_identity(self):
        for profile, level in (("release", None), ("release", "9"), ("debug", "3"),
                               (None, "3")):
            with self.subTest(profile=profile, level=level):
                report = copy.deepcopy(self.reports["linux"])
                for side in ("baseline", "candidate"):
                    for name in ("corpus", "j2k"):
                        section = report[side][name]
                        for record in [section["correctness"], *section["timings"]]:
                            record["identity"]["build_profile"] = profile
                            record["identity"]["release_opt_level"] = level
                self.save("linux", resummarize(report))
                result = self.assert_rejected()
                self.assertTrue("invalid build profile" in result.stderr
                                or "invalid release_opt_level" in result.stderr, result.stderr)

    def test_rejects_a_matched_pair_with_the_wrong_product_build_profile(self):
        for platform in m.PLATFORMS:
            with self.subTest(platform=platform):
                wrong_level = "3" if platform == "linux" else "z"
                report = copy.deepcopy(self.reports[platform])
                for side in ("baseline", "candidate"):
                    for name in ("corpus", "j2k"):
                        section = report[side][name]
                        for record in [section["correctness"], *section["timings"]]:
                            record["identity"]["release_opt_level"] = wrong_level
                self.save(platform, report)
                result = self.assert_rejected()
                self.assertIn("wrong product build profile", result.stderr)

    def test_rejects_legacy_mixed_or_diagnostic_corpus(self):
        for mutation in ('legacy', 'mixed', 'control', 'stale'):
            with self.subTest(mutation=mutation):
                report = copy.deepcopy(self.reports['linux'])
                if mutation == 'legacy':
                    for side in ('baseline', 'candidate'):
                        for name in ('corpus', 'j2k'):
                            for item in report[side][name]['timings']:
                                del item['paired_sampler_for']
                                item['fresh_process_for'] = item['operation']
                elif mutation == 'mixed':
                    report['candidate']['corpus']['timings'][0]['paired_sampler_for'] = m.J2K_OPERATION
                elif mutation == 'control':
                    report['isolated_hevc'] = {}
                else:
                    report['corpus_harness_sha256'] = '0' * 64
                self.save('linux', report)
                self.assert_rejected()

    def test_rejects_wrong_harness_digest(self):
        report = copy.deepcopy(self.reports["linux"])
        report["harness_sha256"] = "0" * 64
        self.save("linux", report)
        result = self.assert_rejected()
        self.assertIn("harness digest mismatch", result.stderr)

    def test_rejects_tampered_build_script_digest(self):
        report = copy.deepcopy(self.reports["linux"])
        report["build_script_sha256"] = "0" * 64
        self.save("linux", report)
        result = self.assert_rejected()
        self.assertIn("build script digest mismatch", result.stderr)

    def test_rejects_stale_build_script_binding_after_repo_change(self):
        (self.repo / m.BUILD_SCRIPT).write_text("fn main() {}\n", encoding="utf-8")
        result = self.assert_rejected()
        self.assertIn("build script digest mismatch", result.stderr)

    def test_rejects_opt_level_drift_even_with_matching_build_script_digest(self):
        script = self.repo / m.BUILD_SCRIPT
        script.write_text("fn main() {}\n", encoding="utf-8")
        report = copy.deepcopy(self.reports["linux"])
        report["build_script_sha256"] = hashlib.sha256(script.read_bytes()).hexdigest()
        for name in ("corpus", "j2k"):
            section = report["candidate"][name]
            for record in [section["correctness"], *section["timings"]]:
                record["identity"]["release_opt_level"] = "2"
        self.save("linux", report)
        result = self.assert_rejected()
        self.assertIn("identity mismatch", result.stderr)

    def test_t_critical_value_matches_exact_tails(self):
        critical3 = m.t_critical(0.05, 18, 3)
        self.assertAlmostEqual(critical3, 7.184868893978111, places=9)
        self.assertLessEqual(m.student_t_survival(critical3, 3), 0.05 / 18)
        self.assertGreater(m.student_t_survival(critical3 - 1e-6, 3), 0.05 / 18)
        critical7 = m.t_critical(0.05, 18, 7)
        self.assertAlmostEqual(critical7, 3.94668386632081, places=9)
        self.assertLessEqual(m.student_t_survival(critical7, 7), 0.05 / 18)
        self.assertGreater(m.student_t_survival(critical7 - 1e-6, 7), 0.05 / 18)
        # Incomplete-beta tail cross-check: t_{0.95,7} is 1.8946 within 1e-3.
        self.assertAlmostEqual(m.student_t_survival(1.8946, 7), 0.05, places=3)
        with self.assertRaises(ValueError):
            m.student_t_survival(-1.0, 7)
        with self.assertRaises(ValueError):
            m.student_t_survival(1.0, 0)
        with self.assertRaises(ValueError):
            m.t_critical(0.05, 0, 7)
        with self.assertRaises(ValueError):
            m.t_critical(0.05, 18, 0)

    def test_rejects_wrong_round_count_missing_samples_and_tampered_statistics(self):
        original = copy.deepcopy(self.reports["linux"])
        for field, value in (("rounds", 2), ("samples_ns", None), ("round_medians_ns", None)):
            with self.subTest(field=field):
                report = copy.deepcopy(original)
                for side in ("baseline", "candidate"):
                    for name in ("corpus", "j2k"):
                        for item in report[side][name]["timings"]:
                            if value is None:
                                item["timing"].pop(field)
                            else:
                                item["timing"][field] = value
                self.save("linux", report)
                self.assert_rejected()
        report = copy.deepcopy(original)
        for side in ("baseline", "candidate"):
            for name in ("corpus", "j2k"):
                for item in report[side][name]["timings"]:
                    item["timing"]["samples_ns"] = item["timing"]["samples_ns"][:-1]
        self.save("linux", report)
        self.assert_rejected()

        report = copy.deepcopy(original)
        for side in ("baseline", "candidate"):
            for name in ("corpus", "j2k"):
                for item in report[side][name]["timings"]:
                    item["timing"]["p90"] += 1
        self.save("linux", report)
        result = self.assert_rejected()
        self.assertIn("recomputed p90 mismatch", result.stderr)

        report = copy.deepcopy(original)
        for side in ("baseline", "candidate"):
            for name in ("corpus", "j2k"):
                for item in report[side][name]["timings"]:
                    item["timing"]["round_medians_ns"][0] += 1
        self.save("linux", report)
        result = self.assert_rejected()
        self.assertIn("round median mismatch", result.stderr)

    def test_rejects_tampered_round_deltas_and_round_alternation(self):
        report = copy.deepcopy(self.reports["linux"])
        report["paired_latency"][0]["round_deltas_ns"][0] += 1
        self.save("linux", report)
        result = self.assert_rejected()
        self.assertIn("paired_latency was tampered with", result.stderr)

        report = copy.deepcopy(self.reports["linux"])
        report["paired_latency"][0]["balanced_delta_sums_ns"][0] += 1
        self.save("linux", report)
        result = self.assert_rejected()
        self.assertIn("paired_latency was tampered with", result.stderr)

        report = copy.deepcopy(self.reports["linux"])
        report["measurement_rounds"][1]["order"] = ["baseline", "candidate"]
        self.save("linux", report)
        result = self.assert_rejected()
        self.assertIn("measurement round alternation mismatch", result.stderr)

    def test_rejects_stale_sign_test_fields(self):
        report = copy.deepcopy(self.reports["linux"])
        report["paired_latency"][0]["paired_differences_ns"] = [0] * m.SAMPLES_PER_SIDE
        report["paired_latency"][0]["positive_differences"] = 0
        self.save("linux", report)
        result = self.assert_rejected()
        # Stale sign-test fields no longer exist in recomputed pairs,
        # so they fail as tampering before the gate is even reached.
        self.assertIn("tampered", result.stderr)
        # The gate itself also rejects stale fields when called directly.
        policy = json.loads(POLICY.read_text(encoding="utf-8"))
        clean = self.reports["linux"]
        maps = {"corpus": {
            "baseline": m.timing_map(clean["baseline"]["corpus"], "test baseline"),
            "candidate": m.timing_map(clean["candidate"]["corpus"], "test candidate")}}
        stale = copy.deepcopy(clean["paired_latency"][0])
        stale["paired_differences_ns"] = [0] * m.SAMPLES_PER_SIDE
        with self.assertRaises(ValueError) as ctx:
            m.check_pairs([stale], maps, "corpus", policy, "test")
        self.assertIn("stale sign-test fields", str(ctx.exception))

    def test_rejects_wrong_warmup_and_sample_count(self):
        for field, value in (("warmup_iterations", 1), ("sample_count", 23)):
            with self.subTest(field=field):
                report = copy.deepcopy(self.reports["linux"])
                for side in ("baseline", "candidate"):
                    for name in ("corpus", "j2k"):
                        for item in report[side][name]["timings"]:
                            item["timing"][field] = value
                self.save("linux", report)
                self.assert_rejected()

    def test_rejects_invalid_policy(self):
        raw = json.loads(POLICY.read_text(encoding="utf-8"))
        for field, value in (("rounds", 2), ("alpha", 0.1),
                             ("significance_family_size", 14),
                             ("t_critical_df7", 5.0),
                             ("policy_rationale", ""),
                             ("required_features",
                              {"video": False, "pdf": True, "raw_full": True}),
                             ("baseline_sha", OTHER_SHA), ("samples", 23)):
            with self.subTest(field=field):
                changed = copy.deepcopy(raw)
                changed[field] = value
                path = self.work / "policy.json"
                path.write_text(json.dumps(changed), encoding="utf-8")
                self.assert_rejected(policy=path)
        changed = copy.deepcopy(raw)
        changed["extra"] = True
        path = self.work / "policy.json"
        path.write_text(json.dumps(changed), encoding="utf-8")
        self.assert_rejected(policy=path)


def baseline_fetch_step(sha=BASELINE_SHA, cat_file_guard=True):
    """Exact pinned-baseline fetch step required immediately after checkout."""
    step = (
        "      - name: Fetch pinned baseline commit for paired parity\n"
        "        shell: bash\n"
        "        run: |\n"
        "          git fetch origin refs/heads/main\n"
    )
    if cat_file_guard:
        step += f"          git cat-file -e {sha}^{{commit}}\n"
    return step


class WorkflowContractTests(unittest.TestCase):
    JOBS = ("parity-linux", "parity-macos", "parity-windows")
    CHECKOUT_STEP = (
        f"      - uses: {CHECKOUT}\n"
        "        with:\n"
        "          ref: ${{ inputs.source_sha }}\n"
        "          fetch-depth: 0\n"
        "          persist-credentials: false\n"
    )

    @classmethod
    def setUpClass(cls):
        cls.release = (ROOT / ".github" / "workflows" / "release.yml").read_text(
            encoding="utf-8")
        cls.evidence = (ROOT / ".github" / "workflows" / "parity-evidence.yml").read_text(
            encoding="utf-8")

    @staticmethod
    def job_block(text, name):
        start = re.search(rf"(?m)^  {re.escape(name)}:\n", text)
        if not start:
            return ""
        following = re.search(r"(?m)^  [a-zA-Z0-9_-]+:\n", text[start.end():])
        end = start.end() + following.start() if following else len(text)
        return text[start.start():end]

    def missing_baseline_fetches(self, text):
        expected = self.CHECKOUT_STEP + baseline_fetch_step()
        return [job for job in self.JOBS
                if expected not in self.job_block(text, job)]

    def test_pdfium_contracts_run_after_pinned_tools_and_before_builds(self):
        linux = self.job_block(self.evidence, "parity-linux")
        windows = self.job_block(self.evidence, "parity-windows")
        maps = ("python3 scripts/test-parity-source-compare.py "
                "CanonicalPdfiumRuntimeTests "
                "ParitySourceCompareTests.test_linux_pdfium_path_matches_map_file_names_not_the_gate_value")
        filesystem = "python3 scripts/test-parity-source-compare.py CanonicalPdfiumRuntimeTests"
        self.assertIn(maps, linux)
        self.assertLess(linux.index("uses: dtolnay/rust-toolchain@"), linux.index(maps))
        self.assertLess(linux.index(maps),
                        linux.index("name: Install product build tools (no system FFmpeg)"))
        self.assertIn(filesystem, windows)
        self.assertNotIn(maps, windows)
        self.assertLess(windows.index("uses: actions/setup-python@"), windows.index(filesystem))
        self.assertLess(windows.index(filesystem),
                        windows.index("name: Checkout pinned vcpkg source"))

    def test_each_parity_job_fetches_pinned_baseline_after_checkout(self):
        self.assertIn(BASELINE_SHA, baseline_fetch_step())
        self.assertEqual(self.missing_baseline_fetches(self.evidence), [])
        self.assertEqual(self.evidence.count(baseline_fetch_step()), len(self.JOBS))

    def test_rejects_baseline_fetch_mutations_in_every_job(self):
        step = baseline_fetch_step()
        checkout = self.CHECKOUT_STEP
        setup = (f"      - uses: {SETUP_PYTHON}\n"
                 "        with:\n          python-version: '3.13'\n")
        mutations = {
            "wrong_sha": (step, step.replace(BASELINE_SHA, OTHER_SHA)),
            "missing_cat_file": (step, baseline_fetch_step(cat_file_guard=False)),
            "out_of_order": (checkout + step, checkout + setup + step),
        }
        for name, (original, replacement) in mutations.items():
            with self.subTest(mutation=name):
                mutated = self.evidence.replace(original, replacement)
                self.assertNotEqual(mutated, self.evidence)
                self.assertEqual(set(self.missing_baseline_fetches(mutated)),
                                 set(self.JOBS))

    def test_rejects_baseline_fetch_in_only_one_or_two_jobs(self):
        step = baseline_fetch_step()
        for removed in (1, 2):
            with self.subTest(removed=removed):
                mutated = self.evidence
                for job in self.JOBS[:removed]:
                    block = self.job_block(mutated, job)
                    self.assertIn(step, block)
                    mutated = mutated.replace(block, block.replace(step, ""), 1)
                self.assertEqual(set(self.missing_baseline_fetches(mutated)),
                                 set(self.JOBS[:removed]))

    def test_product_build_profile_is_shared_by_packaging_and_parity(self):
        profiles = m.load_product_profiles(
            ROOT / "scripts" / "product-build-profile.json")
        self.assertEqual(profiles, {
            "linux": {"build_profile": "release", "release_opt_level": "z"},
            "macos": {"build_profile": "release", "release_opt_level": "3"},
            "windows": {"build_profile": "release", "release_opt_level": "3"},
        })
        linux_package = (ROOT / "scripts" / "package-linux-appdir.sh").read_text(
            encoding="utf-8")
        macos_package = (ROOT / "scripts" / "package-macos-app.sh").read_text(
            encoding="utf-8")
        self.assertIn(
            'export CARGO_PROFILE_RELEASE_OPT_LEVEL="$(python3 '
            '"$script_dir/product_build_profile.py" --platform linux)"', linux_package)
        self.assertNotIn("CARGO_PROFILE_RELEASE_OPT_LEVEL=z", linux_package)
        self.assertIn(
            'export CARGO_PROFILE_RELEASE_OPT_LEVEL="$(python3 '
            '"$script_dir/product_build_profile.py" --platform macos)"', macos_package)
        windows_validation = (ROOT / ".github" / "workflows" /
                              "windows-ffmpeg-validation.yml").read_text(encoding="utf-8")
        self.assertIn(
            "$env:CARGO_PROFILE_RELEASE_OPT_LEVEL = (& python3 "
            "scripts/product_build_profile.py --platform windows | Out-String).Trim()",
            windows_validation)
        ci = (ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
        self.assertIn("python3 scripts/test-release-parity.py", ci)
        for platform, level in (("linux", "z"), ("macos", "3"), ("windows", "3")):
            block = self.job_block(self.evidence, f"parity-{platform}")
            self.assertIn(
                f'python3 scripts/product_build_profile.py --platform {platform}', block)
            self.assertIn("CARGO_PROFILE_RELEASE_OPT_LEVEL", block)
            self.assertEqual(level, profiles[platform]["release_opt_level"])

    def test_release_wires_parity_evidence_before_policy_gate(self):
        job = self.job_block(self.release, "parity-evidence")
        for needle in ("    needs: release-preflight\n",
                       "    permissions:\n      contents: read\n",
                       "    uses: ./.github/workflows/parity-evidence.yml\n",
                       "      source_sha: ${{ needs.release-preflight.outputs.source_sha }}\n"):
            self.assertIn(needle, job)
        verifier = self.job_block(self.release, "verify-release")
        self.assertIn("rehearse-windows-portable, parity-evidence]", verifier)
        self.assertIn("        run: python scripts/test-release-parity.py\n", self.release)
        self.assertIn("          pattern: parity-*\n          merge-multiple: true\n"
                      "          path: audit/parity\n", verifier)
        parity_step = "      - name: Verify paired parity evidence\n"
        gate = verifier.split(parity_step, 1)[1].split("      - name: ", 1)[0]
        self.assertNotIn("        if:", gate)
        self.assertIn("--repo . --expected-sha \"$GITHUB_SHA\"", gate)
        self.assertIn("          audit/parity/linux.json audit/parity/macos.json "
                      "audit/parity/windows.json\n", gate)
        self.assertLess(verifier.index(parity_step), verifier.index("      - name: Verify release policy "))

    def test_reusable_workflow_has_three_pinned_evidence_jobs(self):
        self.assertIn("on:\n  workflow_call:\n    inputs:\n      source_sha:\n", self.evidence)
        self.assertIn("        required: true\n        type: string\n", self.evidence)
        self.assertIn("permissions:\n  contents: read\n", self.evidence)
        self.assertNotIn("publish", self.evidence)
        self.assertNotIn("--corpus tests/preview-corpus", self.evidence)
        self.assertNotIn("package-linux-appdir.sh", self.evidence)
        self.assertNotIn("package-macos-app.sh", self.evidence)
        self.assertNotIn("softprops/action-gh-release", self.evidence)
        self.assertNotIn("workflow_dispatch", self.evidence)
        runners = dict(**{"parity-linux": "ubuntu-latest", "parity-macos": "macos-latest",
                          "parity-windows": "windows-latest"})
        for job, runner in runners.items():
            block = self.job_block(self.evidence, job)
            self.assertTrue(block, f"missing job {job}")
            self.assertIn(f"    runs-on: {runner}\n    timeout-minutes: 90\n", block)
            self.assertIn(f"      - uses: {CHECKOUT}\n", block)
            self.assertIn("          ref: ${{ inputs.source_sha }}\n"
                          "          fetch-depth: 0\n"
                          "          persist-credentials: false\n", block)
            self.assertIn(f"      - uses: {SETUP_PYTHON}\n", block)
            self.assertIn("          python-version: '3.13'\n", block)
            self.assertIn(f"      - uses: {RUST_TOOLCHAIN}\n", block)
            self.assertIn("          toolchain: 1.99.0\n", block)
            self.assertIn(f"      - uses: {RUST_CACHE}\n", block)
            self.assertIn("cargo fetch --locked", block)
            for needle in ("IRIS_PREVIEW_CORPUS_MAX_BYTES:",
                           "IRIS_PREVIEW_CORPUS_TIMEOUT_SECONDS:",
                           "IRIS_PREVIEW_CORPUS_RETRIES:",
                           "IRIS_PREVIEW_CORPUS_RETRY_DELAY_SECONDS:",
                           ):
                self.assertIn(needle, block, f"{job} misses corpus/latency env {needle}")
            # The producer fixes 2 warmups and 8x3 samples; workflow variables
            # for them were inert and must not be offered as choices again.
            self.assertNotIn("IRIS_PREVIEW_LATENCY_WARMUPS:", block)
            self.assertNotIn("IRIS_PREVIEW_LATENCY_SAMPLES:", block)
            self.assertIn("IRIS_PREVIEW_CORPUS_MAX_BYTES: ${{ vars.IRIS_PREVIEW_CORPUS_MAX_BYTES", block)
            self.assertIn("        run: python3 scripts/fetch-preview-corpus.py --output", block)
            self.assertNotIn("--corpus tests/preview-corpus", block)
            platform = job.removeprefix("parity-")
            if platform == "windows":
                # The Windows producer runs from pwsh so the MSVC developer PATH
                # is authoritative; Git bash would shadow MSVC link.exe. The
                # corpus fetch stays on bash, so only the producer step is
                # checked for PowerShell spelling.
                self.assertIn("        shell: pwsh\n        env:\n"
                              "          SOURCE_SHA: ${{ inputs.source_sha }}\n", block)
                marker = "      - name: Produce Windows paired-source parity report\n"
                self.assertIn(marker, block)
                step = block[block.index(marker):].split("\n      - ", 1)[0] + "\n"
                self.assertIn("        shell: pwsh\n", step)
                self.assertIn("$env:SOURCE_SHA", step)
                self.assertIn("$env:RUNNER_TEMP", step)
                self.assertIn("$env:IRIS_VALIDATION_PDFIUM_RUNTIME", step)
                self.assertNotIn('"$SOURCE_SHA"', step)
                self.assertNotIn('"$RUNNER_TEMP', step)
                self.assertNotIn('"$IRIS_VALIDATION_PDFIUM_RUNTIME', step)
                self.assertIn(
                    'python3 scripts/parity_source_compare.py --repo .', step)
                self.assertIn('--corpus "$env:RUNNER_TEMP/iris-preview-corpus"', step)
                self.assertIn(
                    '--pdfium-library "$env:IRIS_VALIDATION_PDFIUM_RUNTIME/pdfium.dll"',
                    step)
                self.assertIn('--output audit/parity/windows.json', step)
                self.assertIn('$ErrorActionPreference = "Stop"', step)
                self.assertIn('if ($LASTEXITCODE -ne 0)', step)
            else:
                self.assertIn("        shell: bash\n        env:\n"
                              "          SOURCE_SHA: ${{ inputs.source_sha }}\n", block)
                pdfium_flag = {
                    "linux": ' --pdfium-library "$RUNNER_TEMP/iris-pdfium-stage/usr/lib/iris/libpdfium.so"',
                }.get(platform, "")
                self.assertNotIn("linux_opt_level_3_diagnostic", block)
                self.assertNotIn("--linux-opt3-faults", block)
                self.assertIn(
                    f'        run: python3 scripts/parity_source_compare.py --repo . '
                    f'--candidate "$SOURCE_SHA" --corpus "$RUNNER_TEMP/iris-preview-corpus"'
                    f'{pdfium_flag} --output audit/parity/{platform}.json\n', block)
            if platform == "linux":
                self.assertIn("sudo apt-get install -y", block)
                for package in ("pkg-config", "clang", "nasm"):
                    self.assertIn(package, block, f"linux misses build package {package}")
                for package in ("libavcodec-dev", "libavformat-dev", "libavutil-dev",
                                "libavfilter-dev", "libavdevice-dev",
                                "libswscale-dev", "libswresample-dev"):
                    self.assertNotIn(package, block, f"linux installs system FFmpeg {package}")
                self.assertIn("./scripts/fetch-pdfium-runtime.sh", block)
                self.assertIn("libpdfium.so", block)
                self.assertIn("IRIS_VERIFY_PDFIUM_PROVENANCE", block)
                self.assertIn(
                    '--pdfium-library "$RUNNER_TEMP/iris-pdfium-stage/usr/lib/iris/'
                    'libpdfium.so"', block)
                self.assertIn("shared-key: parity-linux-cargo", block)
            elif platform == "macos":
                self.assertIn("brew install pkg-config gnupg nasm cmake", block)
                self.assertNotIn("brew install ffmpeg", block)
                self.assertNotIn("--pdfium-library", block)
                self.assertIn("python3 scripts/test-macos-ffmpeg.py", block)
                self.assertIn("IRIS_FFMPEG_JOBS:", block)
                self.assertIn("shared-key: parity-macos-cargo", block)
            else:
                self.assertIn("microsoft/vcpkg", block)
                self.assertIn("b8dfe957ec8b5c0ef5c4b31eea594b8486af744f", block)
                self.assertIn("ilammy/msvc-dev-cmd@0b201ec74fa43914dc39ae48a89fd1d8cb592756 # v1.13.0", block)
                self.assertIn("vcpkg.exe", block)
                self.assertIn("VCPKG_TARGET_TRIPLET: x64-windows-iris-dynamic", block)
                self.assertIn("windows-ffmpeg-source.py", block)
                self.assertIn("windows-ffmpeg-overlay.py derive $portfile $sourceDir", block)
                self.assertIn("gh attestation verify", block)
                self.assertIn("chromium/8138", block)
                self.assertIn("IRIS_VALIDATION_PDFIUM_RUNTIME", block)
                self.assertIn(
                    '--pdfium-library "$env:IRIS_VALIDATION_PDFIUM_RUNTIME/pdfium.dll"', block)
                self.assertIn("shared-key: parity-windows-cargo", block)
            self.assertIn(f"      - uses: {UPLOAD}\n", block)
            self.assertIn(f"          name: parity-{platform}\n"
                          f"          path: audit/parity/{platform}.json\n"
                          "          if-no-files-found: error\n", block)
        self.assertNotIn("linux_opt_level_3_diagnostic", self.evidence)
        self.assertNotIn("--linux-opt3-faults", self.evidence)
        self.assertNotIn("opt3-parity-linux", self.evidence)
        self.assertEqual(self.evidence.count("uses: actions/upload-artifact@"), 3)
        self.assertEqual(self.evidence.count("          name: parity-"), 3)
        self.assertEqual(self.evidence.count("python3 scripts/parity_source_compare.py"), 3)
        self.assertEqual(self.evidence.count("python3 scripts/fetch-preview-corpus.py --output"), 3)

    def test_paired_evidence_jobs_provision_the_pinned_runtime(self):
        linux = self.job_block(self.evidence, 'parity-linux')
        macos = self.job_block(self.evidence, 'parity-macos')
        for needle in ('IRIS_FFMPEG_PREFIX: ${{ github.workspace }}/build/linux-ffmpeg\n',
                       'FFMPEG_DIR: ${{ github.workspace }}/build/linux-ffmpeg\n',
                       'PKG_CONFIG_PATH: ${{ github.workspace }}/build/linux-ffmpeg/lib/pkgconfig\n',
                       'PKG_CONFIG_LIBDIR: ${{ github.workspace }}/build/linux-ffmpeg/lib/pkgconfig\n',
                       'LD_LIBRARY_PATH: ${{ github.workspace }}/build/linux-ffmpeg/lib\n',
                       './scripts/build-linux-ffmpeg.sh\n',
                       'python3 scripts/linux-ffmpeg.py validate "$IRIS_FFMPEG_PREFIX"\n'):
            self.assertIn(needle, linux, f'linux parity misses {needle!r}')
        self.assertNotIn('libavcodec-dev', linux)
        self.assertIn('python3 scripts/macos-ffmpeg.py prepare "$prefix"\n', macos)
        for needle in ('echo "FFMPEG_DIR=$prefix"\n',
                       'echo "PKG_CONFIG_PATH=$prefix/lib/pkgconfig"\n',
                       'echo "PKG_CONFIG_LIBDIR=$prefix/lib/pkgconfig"\n',
                       'echo "DYLD_LIBRARY_PATH=$prefix/lib',
                       'test "$(pkg-config --variable=prefix libavcodec)" = "$prefix"\n'):
            self.assertIn(needle, macos, f'macOS parity misses {needle!r}')
        self.assertNotIn('brew install ffmpeg', macos)
        windows = self.job_block(self.evidence, 'parity-windows')
        self.assertIn('python3 scripts/windows-ffmpeg-overlay.py derive', windows)

    def test_macos_exports_pinned_pkg_config_before_prefix_assertion(self):
        macos = self.job_block(self.evidence, "parity-macos")
        marker = "      - name: Build pinned FFmpeg runtime for macOS parity smoke\n"
        self.assertIn(marker, macos)
        step = macos[macos.index(marker):].split("\n      - ", 1)[0] + "\n"
        prepare = '          python3 scripts/macos-ffmpeg.py prepare "$prefix"\n'
        exports = ('          export PKG_CONFIG_PATH="$prefix/lib/pkgconfig"\n'
                   '          export PKG_CONFIG_LIBDIR="$prefix/lib/pkgconfig"\n')
        assertion = '          test "$(pkg-config --variable=prefix libavcodec)" = "$prefix"\n'
        self.assertIn(prepare, step)
        self.assertIn(exports, step)
        self.assertIn(assertion, step)
        self.assertLess(step.index(prepare), step.index(exports))
        self.assertLess(step.index(exports), step.index(assertion))
        self.assertIn('          } >> "$GITHUB_ENV"\n', step)
        for needle in ('echo "FFMPEG_DIR=$prefix"',
                       'echo "PKG_CONFIG_PATH=$prefix/lib/pkgconfig"',
                       'echo "PKG_CONFIG_LIBDIR=$prefix/lib/pkgconfig"',
                       'echo "DYLD_LIBRARY_PATH=$prefix/lib'):
            self.assertIn(needle, step)

    def test_windows_restores_pinned_vcpkg_root_after_msvc_setup(self):
        windows = self.job_block(self.evidence, "parity-windows")
        self.assertIn(
            "      IRIS_PARITY_VCPKG_ROOT: ${{ github.workspace }}/.vcpkg-validation\n",
            windows)
        self.assertIn(
            "      - name: Restore isolated vcpkg root after MSVC setup\n"
            "        shell: pwsh\n"
            "        run: |\n"
            '          $ErrorActionPreference = "Stop"\n'
            "          $root = $env:IRIS_PARITY_VCPKG_ROOT\n"
            '          if ([string]::IsNullOrWhiteSpace($root)) { throw "IRIS_PARITY_VCPKG_ROOT is not set" }\n'
            '          if (!(Test-Path -LiteralPath $root -PathType Container)) { throw "pinned vcpkg checkout missing: $root" }\n'
            '          "VCPKG_ROOT=$root" >> $env:GITHUB_ENV\n',
            windows)
        self.assertNotIn('"VCPKG_ROOT=$env:VCPKG_ROOT" >> $env:GITHUB_ENV', windows)

    def test_windows_producer_runs_from_pwsh_without_linker_workaround(self):
        windows = self.job_block(self.evidence, "parity-windows")
        # LINK supplies linker *arguments*, not the linker executable; rustc
        # still resolves link.exe through PATH, so no LINK/GITHUB_PATH export
        # can select MSVC over Git bash link.exe.
        self.assertNotIn("LINK=", windows)
        self.assertNotIn("Bind MSVC linker", windows)
        self.assertNotIn("VCToolsInstallDir", windows)
        setup = (
            "      - name: Set up MSVC developer environment (x64)\n"
            "        uses: ilammy/msvc-dev-cmd@0b201ec74fa43914dc39ae48a89fd1d8cb592756 # v1.13.0\n"
            "        with:\n"
            "          arch: x64\n"
        )
        marker = "      - name: Produce Windows paired-source parity report\n"
        self.assertIn(setup, windows)
        self.assertIn(marker, windows)
        self.assertLess(windows.index(setup), windows.index(marker))
        step = windows[windows.index(marker):].split("\n      - ", 1)[0] + "\n"
        self.assertIn("        shell: pwsh\n", step)
        self.assertNotIn("        shell: bash\n", step)
        for needle in ('$ErrorActionPreference = "Stop"',
                       "$env:SOURCE_SHA",
                       "$env:RUNNER_TEMP",
                       "$env:IRIS_VALIDATION_PDFIUM_RUNTIME",
                       'python3 scripts/parity_source_compare.py --repo .',
                       '--corpus "$env:RUNNER_TEMP/iris-preview-corpus"',
                       '--pdfium-library "$env:IRIS_VALIDATION_PDFIUM_RUNTIME/pdfium.dll"',
                       "--output audit/parity/windows.json",
                       "if ($LASTEXITCODE -ne 0)"):
            self.assertIn(needle, step, f"Windows producer misses {needle!r}")
        for stale in ('"$SOURCE_SHA"', '"$RUNNER_TEMP',
                      '"$IRIS_VALIDATION_PDFIUM_RUNTIME', '"LINK=$linker"'):
            self.assertNotIn(stale, step, f"Windows producer keeps bash/LINK spelling {stale!r}")
        self.assertNotIn("GITHUB_PATH", step)

    def test_each_parity_job_fetches_bytes_into_its_corpus_directory(self):
        jobs = ["parity-linux", "parity-macos", "parity-windows"]
        self.assertEqual(len(jobs), 3)
        for job in jobs[:10]:
            block = self.job_block(self.evidence, job)
            self.assertTrue(block, f"missing job {job}")
            fetches = re.findall(
                r'python3 scripts/fetch-preview-corpus\.py --output "?([^"\s\n]+)"?', block)
            smokes = re.findall(
                r'python3 scripts/parity_source_compare\.py[^\n]*?--corpus "?([^"\s\n]+)"?', block)
            self.assertEqual(len(fetches), 1, f"{job} must fetch corpus bytes once")
            self.assertEqual(len(smokes), 1, f"{job} must run the parity smoke once")
            fetch_dir, corpus_dir = fetches[0].rstrip('"'), smokes[0].rstrip('"')
            # The Windows producer runs from pwsh ($env:RUNNER_TEMP) while the
            # fetch stays on bash ($RUNNER_TEMP); both name the same job-local dir.
            norm = lambda value: value.replace("$env:", "$")
            for value in (fetch_dir, corpus_dir):
                self.assertLessEqual(len(value), 256, f"{job} corpus path is unbounded")
                self.assertNotIn("tests/preview-corpus", value, f"{job} uses manifest-only corpus")
            self.assertEqual(norm(fetch_dir), norm(corpus_dir),
                             f"{job} must pass its fetched bytes as --corpus, not a manifest")
            self.assertIn("RUNNER_TEMP", fetch_dir, f"{job} corpus must be job-local")
            self.assertIn("iris-preview-corpus", fetch_dir, f"{job} corpus must be a fresh dir")


class CiPerformanceEvidenceTests(unittest.TestCase):
    def test_scroll_benchmark_uses_shipped_linux_profile(self):
        ci = (Path(__file__).resolve().parents[1] / ".github" / "workflows"
              / "ci.yml").read_text(encoding="utf-8")
        start = ci.index("      - name: UI virtual scroll performance acceptance\n")
        perf = ci[start:].split("\n      - ", 1)[0]
        self.assertIn(
            "        run: |\n"
            "          export CARGO_PROFILE_RELEASE_OPT_LEVEL=\"$(python3 "
            "scripts/product_build_profile.py --platform linux)\"\n"
            "          cargo run --release -p iris-ui-shell --example "
            "virtual_scroll_perf --no-default-features --features minimal --locked\n",
            perf)
        self.assertNotIn("IRIS_MAX_LINUX_RELEASE_BYTES", perf)
        size_start = ci.index("      - name: Product binary size upper bound\n")
        size = ci[size_start:].split("\n      - ", 1)[0]
        self.assertIn("test \"$actual\" -le \"$IRIS_MAX_LINUX_RELEASE_BYTES\"", size)
        self.assertLess(size_start, start)
        product_start = ci.index("      - name: Product default release build (Ubuntu)\n")
        product = ci[product_start:].split("\n      - ", 1)[0]
        profile_line = ("export CARGO_PROFILE_RELEASE_OPT_LEVEL=\"$(python3 "
                        "scripts/product_build_profile.py --platform linux)\"")

        def profile_step(step):
            lines = [line.strip() for line in step.splitlines()
                     if "CARGO_PROFILE_RELEASE_OPT_LEVEL=" in line]
            self.assertEqual(len(lines), 1, "each Linux release step must set one profile")
            return lines[0]

        self.assertEqual(profile_step(product), profile_line)
        self.assertEqual(profile_step(perf), profile_line)

    def test_scroll_benchmark_excludes_unfinished_thumbnail_tasks(self):
        example = (Path(__file__).resolve().parents[1] / "crates" / "ui-shell"
                   / "examples" / "virtual_scroll_perf.rs").read_text(encoding="utf-8")
        self.assertIn('format!("asset-{index:06}.dat")', example)
        self.assertIn("drops every iced Task", example)


if __name__ == "__main__":
    unittest.main()
