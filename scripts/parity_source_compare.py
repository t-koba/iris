#!/usr/bin/env python3
"""Paired-source measurement producer; no product-wide parity claim or threshold change.

Builds detached worktrees for two exact source revisions, builds the pinned
same-operation sampler helper once per side, keeps both helpers alive, and
interleaves short requests for the SAME operation in reversed B/C then C/B
order across sixteen rounds x fifteen matched pairs per operation (240 samples
per side per operation plus two warmups). Opposite-order round pairs cancel a
shared timing-drift component only when its increments across the two
reversed-order rounds are approximately equal (as with a locally linear
profile under symmetric timing); they do not remove arbitrary monotone or
curved drift. Each timing record keeps its 240 chronological samples for audit
and pooled median reporting plus sixteen block medians (round_medians_ns), one
per round; paired records carry round-by-round candidate-minus-baseline deltas
(round_deltas_ns) and eight order-balanced sums (balanced_delta_sums_ns
= [d0+d1, d2+d3, d4+d5, d6+d7, d8+d9, d10+d11, d12+d13, d14+d15]). The verifier
averages the eight estimates and applies the configured magnitude/t criteria;
curvature can leave a systematic residual and cause a false slowdown report.
Correctness/input/output/build identity is validated once per helper at
startup and every sample is output-validated inside the helper; no per-block
processes are spawned. The Linux fault probe keeps its sequential workload.
Helper protocol reads have a configurable finite timeout
(IRIS_PARITY_SAMPLER_IO_SECONDS, default min(120, command timeout)); stderr is
drained continuously with only a bounded excerpt retained. This script writes a
bounded JSON report for the existing release-parity verifier;
it does not upload corpus bytes, change policy thresholds, or itself assert parity.
Baseline dependencies may need network; run with
CARGO_NET_OFFLINE=true only when both dependency sets are already cached.
With --aa-control, baseline and candidate must be the same revision; the report
is then labeled as a same-build noise-floor control for diagnostic comparison
only and can never satisfy the release gate. With --aa-positive-control (or
--aa-control with --positive-output), the candidate helper injects a
deterministic IRIS_PAIRED_SLOWDOWN_NS sleep inside the measured interval; the
positive-control report is diagnostic-only, never gate evidence, and must show
the injected slowdown via the existing equivalence analysis.
With --harness-revision, staged examples come from that revision on both sides to
isolate staged-harness layout effects; the report carries harness_revision and is
diagnostic-only, never gate evidence (note default harness_sha256 still records the staged harness digest).
"""

import argparse
import copy
from contextlib import ExitStack, contextmanager
import hashlib
import importlib.util
import json
import ntpath
import os
from pathlib import Path
import posixpath
import queue
import re
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import tomllib

ROOT = Path(__file__).resolve().parents[1]
BASELINE_SHA = "8e55c491f27b3cb9ca7c7245610812d3e7dcb5cc"
EXAMPLES = Path("crates/thumb-preview/examples")
FAULT_ENV = "IRIS_OPT3_HEVC_FAULTS"
CORPUS_HARNESS = "preview_corpus_smoke.rs"
HARNESS = "j2k_corpus_smoke.rs"
GENERATOR = "generate_j2k_fixture.rs"
BUILD_SCRIPT = Path("crates/thumb-preview/build.rs")
STAGED_EXAMPLES = (CORPUS_HARNESS, HARNESS, GENERATOR)
PDFIUM_REQUIRE_ENV = "IRIS_PDFIUM_REQUIRE_LIBRARY"
PDFIUM_LIBRARY_NAMES = {
    "linux": "libpdfium.so", "darwin": "libpdfium.so", "win32": "pdfium.dll",
}
FIXTURE = "paired-j2k.jp2"
FIXTURE_SHA256 = "e44d3480025d87433287c64775c0486cc2e6f7369c6df5b8a249d89f6d2a2caa"
FIXTURE_SIZE = 393
J2K_OPERATION = "image_generic::extract_image_thumbnail_from_bytes"
HEVC_OPERATION = "video::extract_hevc_thumbnail"
HEVC_CONTROLS = ('isolated_hevc', 'hevc_after_pins', 'hevc_after_jpeg', 'hevc_after_cr3',
                 'hevc_after_h264')
HEVC_PHASES_MARKER = 'HEVC_PHASES '
HEVC_PHASE_KEYS = ('open_ns', 'decode_ns', 'scale_ns', 'repack_ns', 'encode_ns',
                     'library_ns')
HEVC_PHASES_SCHEMA = 'iris.hevc_phases.v1'
HEVC_PHASES_SLOWDOWN_ENV = 'IRIS_HEVC_PHASES_SLOWDOWN_NS'
CORPUS_INPUTS = {
    "image_generic::extract_image_thumbnail": "landscape.jpg",
    "raw::extract_raw_thumbnail": "canon-eos-r.cr3",
    "video::extract_video_thumbnail": "bunny.mp4",
    "pdf::extract_pdf_thumbnail": "one-page.pdf",
    HEVC_OPERATION: "hevc.mp4",
}
PREVIEW_OPERATIONS = set(CORPUS_INPUTS)
# Source revision and Cargo.lock legitimately differ; runner/toolchain identity must not.
IDENTITY_SCHEMA = "iris.preview_identity.v2"
IDENTITY_KEYS = (
    "identity_schema", "rustc", "target_os", "target_arch", "runner_name", "runner_os",
    "runner_arch", "runner_image_os", "runner_image_version", "cpu_model",
    "available_parallelism", "build_profile", "release_opt_level", "features",
    "ffmpeg_runtime",
)
MAX_COMMAND_BYTES = 65536
MAX_ERROR_BYTES = 4096
MAX_REPORT_BYTES = 266240
COMMAND_SECONDS = int(os.environ.get("IRIS_PARITY_SOURCE_COMMAND_SECONDS", "1800"))
SAMPLER_IO_SECONDS = int(os.environ.get(
    "IRIS_PARITY_SAMPLER_IO_SECONDS", str(min(COMMAND_SECONDS, 120))))
SAMPLER_STDOUT_QUEUE_LINES = 8
SAMPLER_STDERR_CHUNK_BYTES = 4096
SAMPLER_THREAD_JOIN_SECONDS = 5
SHA_PATTERN = re.compile(r"(?:[0-9a-f]{40}|[0-9a-f]{64})\Z")
SHA256_PATTERN = re.compile(r"[0-9a-f]{64}\Z")
CORPUS_MANIFEST = Path("tests/preview-corpus/fixtures.json")
PARITY_CLAIM = "none; report-only diagnostic, release hold unchanged"
AA_CONTROL_MARKER = "aa-same-build"
HARNESS_OVERRIDE_MARKER = "harness-override"
POSITIVE_CONTROL_MARKER = "aa-positive-control"
POSITIVE_SLOWDOWN_NS = 3000000
_RELEASE_PARITY_MODULE = None


def release_parity_module():
    """Load the sibling release-parity gate for the shared detection computation.

    Cached after the first load; any load failure fails closed before a
    positive report is written.
    """
    global _RELEASE_PARITY_MODULE
    if _RELEASE_PARITY_MODULE is None:
        try:
            spec = importlib.util.spec_from_file_location(
                'iris_release_parity',
                Path(__file__).with_name('release-parity.py'))
            require(spec is not None and spec.loader is not None,
                    'positive-control shared computation unavailable')
            module = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(module)
        except ValueError:
            raise
        except Exception as error:
            require(False, 'positive-control shared computation '
                           f'unavailable: {error}')
        _RELEASE_PARITY_MODULE = module
    return _RELEASE_PARITY_MODULE


def positive_control_policy():
    return release_parity_module().load_policy(
        Path(__file__).with_name('release-parity.json'))


def positive_detection_outcomes(body):
    """Shared positive-control outcomes; raises only on malformed input."""
    return release_parity_module().positive_control_outcomes(
        body, positive_control_policy())


def require_positive_detection(body):
    """Fail closed unless detected; the decision is the shared summary's."""
    release_parity_module().positive_control_summary(
        body, positive_control_policy())
SLOWDOWN_ENV = "IRIS_PAIRED_SLOWDOWN_NS"
SAMPLER_MODE = "--paired-sampler"
SAMPLER_READY = "SAMPLER_READY"
SAMPLER_CORPUS_MARKER = "SAMPLER_CORPUS_CORRECTNESS "
SAMPLER_J2K_MARKER = "SAMPLER_J2K_CORRECTNESS "
SAMPLER_SAMPLE_MARKER = "SAMPLE "
SAMPLER_QUIT = "QUIT"
SAMPLER_OPERATIONS = tuple(list(CORPUS_INPUTS) + [J2K_OPERATION])
FFMPEG_POLICY = Path("packaging/linux/ffmpeg.json")
PINNED_FFMPEG_LICENSE = "LGPL version 2.1 or later"
# Windows uses the pinned vcpkg port, whose MSVC/platform flags necessarily differ
# from the Linux/macOS upstream recipe. Require the same ABI/license and the
# pinned port's safety invariants instead of the POSIX configure string.
WINDOWS_FFMPEG_REQUIRED_FLAGS = (
    "--disable-ffmpeg", "--disable-autodetect", "--enable-w32threads",
    "--toolchain=msvc", "--target-os=win32",
)
WINDOWS_FFMPEG_FORBIDDEN_FLAGS = (
    "--enable-gpl", "--enable-version3", "--enable-nonfree", "--enable-ffmpeg",
)


WINDOWS_SEPARATOR = '\\'


def require(ok, message):
    if not ok:
        raise ValueError(message)


# 16 interleaved rounds x 15 samples = 240 samples per side; every adjacent pair has opposite order.
WARMUPS_PER_BLOCK = 2
def _alternating_round_order(count):
    return tuple(('baseline', 'candidate') if index % 2 == 0
                 else ('candidate', 'baseline') for index in range(count))


ROUNDS = 16
BLOCK_SAMPLES = 15
SAMPLES_PER_SIDE = ROUNDS * BLOCK_SAMPLES
ROUND_ORDER = _alternating_round_order(ROUNDS)


def measurement_rounds():
    """Declare the executed alternation for audit; the verifier pins this plan."""
    return [dict(round=number, order=list(order))
            for number, order in enumerate(ROUND_ORDER, 1)]


def report_path_module(value, platform=None):
    """Select the path syntax that produced a report path.

    An explicit platform pins the syntax; otherwise a drive prefix, UNC or
    extended prefix, or a backslash without a leading POSIX slash, means
    Windows. All other paths use POSIX syntax.
    """
    require(platform is None or platform in ('linux', 'macos', 'windows'),
            'invalid report path platform')
    windows = (value.startswith(WINDOWS_SEPARATOR * 2) or re.match(r'[A-Za-z]:', value) is not None
               or (WINDOWS_SEPARATOR in value and not value.startswith('/')))
    return ntpath if platform == 'windows' or (platform is None and windows) else posixpath


def report_path_parts(value, platform=None):
    """Return (parent, name) in the producing platform's path syntax.

    Windows paths are normalized with ntpath, lose an extended-length prefix
    and compare case-insensitively; POSIX paths are normalized with posixpath
    and keep their case. Invalid paths fail closed.
    """
    require(type(value) is str and value.strip(), 'invalid report path')
    value = value.strip()
    module = report_path_module(value, platform)
    prefix = WINDOWS_SEPARATOR * 2 + '?' + WINDOWS_SEPARATOR
    if module is ntpath and value.startswith(prefix):
        value = value[len(prefix):]
    require(value.strip(), 'invalid report path')
    parent, name = module.split(module.normpath(value))
    if module is ntpath:
        return parent.casefold(), name.casefold()
    return parent, name


def report_path(value, platform=None):
    """Normalize a report path using the producing platform's syntax."""
    parent, name = report_path_parts(value, platform)
    return report_path_module(value, platform).join(parent, name)


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def pinned_ffmpeg_identity(repo=ROOT):
    """Derive the runtime identity shipped from the pinned upstream source.

    Only the current verifier's own pin is trusted; a paired worktree cannot
    redefine what counts as the pinned runtime by changing its copy of the
    policy file.
    """
    policy = json.loads((Path(repo) / FFMPEG_POLICY).read_text(encoding='utf-8'))
    version = policy.get('avcodec_version')
    flags = policy.get('configure_flags')
    require(type(version) is list and len(version) == 3
            and all(type(part) is int and 0 <= part <= 255 for part in version),
            'invalid pinned avcodec_version')
    require(type(flags) is list and flags
            and all(type(flag) is str and flag for flag in flags),
            'invalid pinned configure_flags')
    major, minor, micro = version
    return dict(codec_version=(major << 16) | (minor << 8) | micro,
                configuration=' '.join(flags), license=PINNED_FFMPEG_LICENSE)


def ffmpeg_configuration(value):
    """Normalize the configure command recorded by libavcodec.

    Production builds add their own prefix/libdir; those paths are not part of
    the runtime identity. Every other flag is compared exactly.
    """
    require(type(value) is str and value.strip(), 'invalid FFmpeg configuration')
    flags = shlex.split(value)
    selected = [flag for flag in flags
                if not flag.startswith(('--prefix=', '--libdir='))]
    return ' '.join(selected)


def run(command, cwd, env, label):
    """Bound retained diagnostics; fail closed on oversized success output."""
    with tempfile.TemporaryFile() as stdout, tempfile.TemporaryFile() as stderr:
        process = subprocess.Popen([str(item) for item in command], cwd=cwd, env=env,
                                   stdout=stdout, stderr=stderr, start_new_session=True)
        try:
            code = process.wait(timeout=COMMAND_SECONDS)
        except BaseException:
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            process.wait()
            raise
        stderr.seek(0, os.SEEK_END)
        stderr.seek(max(0, stderr.tell() - MAX_ERROR_BYTES))
        tail = stderr.read().decode('utf-8', 'replace').strip()
        stdout.seek(0, os.SEEK_END)
        size = stdout.tell()
        require(code == 0, f"{label} failed (exit {code}): {tail}")
        require(size <= MAX_COMMAND_BYTES, f"{label} stdout exceeds command budget")
        stdout.seek(0)
        return stdout.read().decode('utf-8'), tail


def parse_records(text, operations, label, probe=False):
    """Accept exactly one correctness record, the latency set and an optional runtime."""
    correctness, timings, runtimes = [], [], []
    faults = None
    for line in text.splitlines():
        if line.startswith('PREVIEW_HEVC_FAULTS'):
            match = re.fullmatch(r'PREVIEW_HEVC_FAULTS ([0-9]{1,20}) ([0-9]{1,20})', line)
            require(probe and faults is None and match
                    and operations in (PREVIEW_OPERATIONS, {HEVC_OPERATION}),
                    f'{label}: unexpected, duplicate or malformed HEVC fault record')
            minor, major = map(int, match.groups())
            require(max(minor, major) < 2**64, f'{label}: HEVC fault count overflow')
            faults = dict(minor=minor, major=major)
            continue
        if line.startswith('PREVIEW_PDFIUM_RUNTIME '):
            record = json.loads(line[len('PREVIEW_PDFIUM_RUNTIME '):])
            require(type(record) is dict and set(record) == {'path', 'required'}
                    and type(record['path']) is str and type(record['required']) is bool,
                    f'{label}: invalid pdfium runtime record')
            require(not runtimes, f'{label}: duplicate pdfium runtime record')
            runtimes.append(record)
            continue
        for marker, records, record_type in (
            ('PREVIEW_CORRECTNESS ', correctness, 'iris.preview_correctness.v1'),
            ('PREVIEW_LATENCY ', timings, 'iris.preview_latency.v1'),
        ):
            if line.startswith(marker):
                record = json.loads(line[len(marker):])
                require(record.get('record') == record_type, f'{label}: unexpected record type')
                records.append(record)
    require(len(correctness) == 1, f'{label}: expected one correctness record')
    require({item['operation'] for item in timings} == set(operations)
            and len(timings) == len(operations), f'{label}: latency operation set mismatch')
    require(all(item['passed'] is True for item in correctness), f'{label}: correctness failed')
    for item in timings:
        timing = item.get('timing')
        samples = timing.get('samples_ns') if type(timing) is dict else None
        require(type(samples) is list and samples
                and all(type(sample) is int and sample >= 0 for sample in samples)
                and len(samples) == timing.get('sample_count'),
                f'{label}: invalid chronological samples for {item["operation"]}')
    section = dict(correctness=correctness[0], timings=timings,
                   pdfium_runtime=runtimes[0] if runtimes else None)
    if operations == PREVIEW_OPERATIONS and not probe:
        validate_exported_section(section, operations, label)
        for item in timings:
            timing = item['timing']
            require(item['identity'] == correctness[0]['identity'],
                    f'{label}: child identity mismatch')
            require(timing['warmup_iterations'] == WARMUPS_PER_BLOCK
                    and timing['sample_count'] == BLOCK_SAMPLES,
                    f'{label}: child timing budget mismatch')
    if probe:
        require(all('fresh_process_for' not in item for item in timings),
                f'{label}: unexpected isolated timing in diagnostic')
        require(faults is not None, f'{label}: missing HEVC fault record')
        require(all(item['identity']['target_os'] == 'linux'
                    and item['identity']['release_opt_level'] == '3' for item in timings),
                f'{label}: expected Linux opt-level 3 timings')
        section['hevc_page_faults'] = faults
    return section


def percentile(sorted_values, percent):
    """Match the harness's percentile index over an already sorted vector."""
    return sorted_values[(len(sorted_values) - 1) * percent // 100]


def timing_statistics(samples, label):
    """Recompute the harness statistics from pooled chronological samples."""
    require(type(samples) is list and samples
            and all(type(sample) is int and sample >= 0 for sample in samples),
            f'{label}: invalid chronological samples')
    ordered = sorted(samples)
    median = percentile(ordered, 50)
    deviations = sorted(abs(sample - median) for sample in samples)
    return dict(min=ordered[0], median=median, p90=percentile(ordered, 90),
                median_absolute_deviation=percentile(deviations, 50), max=ordered[-1])


def round_block_medians(samples, label):
    """Return the sixteen block medians for 240 pooled chronological samples."""
    require(type(samples) is list and len(samples) == SAMPLES_PER_SIDE
            and all(type(sample) is int and sample >= 0 for sample in samples),
            f'{label}: invalid chronological samples for block medians')
    require(ROUNDS * BLOCK_SAMPLES == SAMPLES_PER_SIDE,
            f'{label}: invalid paired sample budget')
    medians = []
    for index in range(ROUNDS):
        chunk = samples[index * BLOCK_SAMPLES:(index + 1) * BLOCK_SAMPLES]
        require(len(chunk) == BLOCK_SAMPLES,
                f'{label}: invalid round block size')
        medians.append(percentile(sorted(chunk), 50))
    return medians


def pinned_corpus_fixtures():
    """Read the verifier's own pinned corpus manifest, never a candidate's.

    Only manifest fields needed for input pinning are accepted; a corrupted or
    incomplete pin file fails closed instead of silently narrowing coverage.
    """
    manifest = json.loads((ROOT / CORPUS_MANIFEST).read_text(encoding='utf-8'))
    require(type(manifest) is dict, 'invalid pinned corpus manifest')
    files = manifest.get('files')
    require(type(files) is list and files, 'invalid pinned corpus manifest files')
    pins = {}
    for entry in files:
        require(type(entry) is dict, 'invalid pinned corpus manifest entry')
        filename, sha256, size = entry.get('filename'), entry.get('sha256'), entry.get('size')
        require(type(filename) is str and filename and filename not in pins,
                'invalid or duplicate pinned corpus filename')
        require(type(sha256) is str and SHA256_PATTERN.fullmatch(sha256) is not None,
                f'invalid pinned corpus sha256 for {filename}')
        require(type(size) is int and size > 0, f'invalid pinned corpus size for {filename}')
        pins[filename] = (sha256, size)
    return pins


def validate_exported_section(section, operations, label):
    """Reapply the producer's record rules to an exported report section.

    ``operations`` is the exact timing set requested for this section. Corpus
    fixtures are checked against the verifier's own pinned manifest; a J2K
    section is checked against the single shared fixture pin. This boundary
    check cannot be satisfied by agreeing mutations on both sides of a pair.
    """
    require(type(section) is dict, f'{label}: exported section must be an object')
    require(type(operations) in (list, tuple, set) and operations
            and all(type(item) is str and item for item in operations),
            f'{label}: invalid requested operations')
    expected_operations = set(operations)
    pins = ({FIXTURE: (FIXTURE_SHA256, FIXTURE_SIZE)}
            if expected_operations == {J2K_OPERATION} else pinned_corpus_fixtures())

    correctness = section.get('correctness')
    require(type(correctness) is dict, f'{label}: invalid correctness record')
    require(correctness.get('record') == 'iris.preview_correctness.v1',
            f'{label}: unexpected correctness record type')
    require(correctness.get('passed') is True,
            f'{label}: correctness.passed must be true')

    fixtures = correctness.get('fixtures')
    require(type(fixtures) is list and fixtures,
            f'{label}: correctness fixture coverage is empty or invalid')
    require(all(type(item) is dict for item in fixtures),
            f'{label}: invalid correctness fixture record')
    seen = set()
    for fixture in fixtures:
        filename, sha256, size = (fixture.get('filename'), fixture.get('sha256'),
                                  fixture.get('size_bytes'))
        require(type(filename) is str and filename and filename not in seen,
                f'{label}: invalid or duplicate fixture filename')
        seen.add(filename)
        require(type(sha256) is str and SHA256_PATTERN.fullmatch(sha256) is not None,
                f'{label}: invalid fixture sha256 for {filename}')
        require(type(size) is int and size > 0,
                f'{label}: invalid fixture size_bytes for {filename}')
        require(type(fixture.get('output')) is dict,
                f'{label}: invalid fixture output for {filename}')

    timings = section.get('timings')
    require(type(timings) is list and timings
            and all(type(item) is dict for item in timings),
            f'{label}: invalid or empty timing records')
    observed = []
    for record in timings:
        operation = record.get('operation')
        require(type(operation) is str and operation not in observed,
                f'{label}: duplicate or invalid timing operation')
        observed.append(operation)
        input_pin = record.get('input')
        require(type(input_pin) is dict, f'{label}: invalid timing input for {operation}')
        input_filename = input_pin.get('filename')
        require(type(input_filename) is str and input_filename in pins,
                f'{label}: timing input is not a pinned input for {operation}')
        require(input_pin.get('sha256') == pins[input_filename][0]
                and input_pin.get('size_bytes') == pins[input_filename][1],
                f'{label}: timing input pin mismatch for {operation}')
    require(set(observed) == expected_operations
            and len(observed) == len(expected_operations),
            f'{label}: timing operation set mismatch')

    require(seen == set(pins), f'{label}: fixture coverage does not match pinned inputs')
    for fixture in fixtures:
        sha256, size = pins[fixture['filename']]
        require(fixture['sha256'] == sha256 and fixture['size_bytes'] == size,
                f'{label}: {fixture["filename"]} fixture pin mismatch')

    if expected_operations == PREVIEW_OPERATIONS:
        require('hevc_page_faults' not in section, f'{label}: diagnostic corpus')
        require(observed == list(CORPUS_INPUTS), f'{label}: unexpected sampler order')
        outputs = {item['filename']: item['output'] for item in fixtures}
        for item in timings:
            operation = item['operation']
            filename = CORPUS_INPUTS[operation]
            require('fresh_process_for' not in item,
                    f'{label}: stale per-block process marker for {operation}')
            require(item.get('paired_sampler_for') == operation
                    and item['input']['filename'] == filename,
                    f'{label}: missing or mismatched paired sampler for {operation}')
            compare_output(outputs[filename], item['output'], f'{label}: {operation} child')
            if filename == 'one-page.pdf':
                pixels = item['output'].get('decoded_rgb_sha256')
                require(type(pixels) is str and SHA256_PATTERN.fullmatch(pixels),
                        f'{label}: missing PDF child pixel digest')
    elif expected_operations == {J2K_OPERATION}:
        require('hevc_page_faults' not in section, f'{label}: diagnostic J2K')
        require(len(fixtures) == 1 and len(timings) == 1,
                f'{label}: J2K section must hold one fixture and one timing')
        require('fresh_process_for' not in timings[0],
                f'{label}: stale per-block process marker for J2K')
        require(timings[0].get('paired_sampler_for') == J2K_OPERATION,
                f'{label}: missing or mismatched paired sampler for J2K')
        require(timings[0].get('uses_ffmpeg') is False,
                f'{label}: J2K uses_ffmpeg mismatch')
        compare_output(fixtures[0]['output'], timings[0]['output'],
                       f'{label}: J2K child')
        pixels = timings[0]['output'].get('decoded_rgb_sha256')
        require(type(pixels) is str and SHA256_PATTERN.fullmatch(pixels) is not None,
                f'{label}: missing J2K child pixel digest')


def identity_pair(baseline, candidate):
    """Runner, CPU and toolchain identity must match; source revision need not."""
    if baseline.get("identity_schema") != candidate.get("identity_schema"):
        return False
    return all(baseline.get(key) == candidate.get(key) for key in IDENTITY_KEYS)


def pdfium_library_name():
    """Platform-specific filename of the PDFium library staged for smokes."""
    return PDFIUM_LIBRARY_NAMES[sys.platform]


def canonical_pdfium_runtime(runtime, staged, label):
    """Prove on the producing filesystem that the loader used the staged file.

    The smoke prints the path of the module it actually loaded; Windows may
    report an 8.3 short name for the very same file. Resolve both paths on the
    producing filesystem rather than trusting their spelling, and emit only
    the staged library's canonical path so the report cannot claim a different
    file identity from the one verified here.
    """
    require(type(runtime) is dict and runtime.get('required') is True,
            f'{label}: pdfium runtime record does not require the staged library')
    loaded = runtime.get('path')
    require(type(loaded) is str and loaded.strip(),
            f'{label}: invalid pdfium runtime path')
    # /proc/self/maps right-aligns its pathname field; accept that padding but
    # compare file identity only after removing it.
    loaded = loaded.strip()
    staged = Path(staged).resolve()
    require(staged.is_file(), f'{label}: staged PDFium library is missing')
    require(os.path.isfile(loaded), f'{label}: loaded PDFium library is missing')
    require(os.path.samefile(loaded, staged),
            f'{label}: loaded PDFium library is not the staged file')
    return dict(path=str(staged), required=True)


def stage_pdfium_library(source, checkout, label):
    """Copy the verified runtime into a worktree and return its exact path.

    The candidate's required-library gate accepts only a local candidate that
    canonicalizes to this file. The shared harness reports the module actually
    loaded by each process; the unpinned baseline may report a system copy, so
    the runtime line is not by itself provenance for that side.
    """
    source = Path(source).resolve()
    name = pdfium_library_name()
    require(source.is_file() and source.name == name,
            f"{label}: staged PDFium library must be a local {name} file")
    target = (Path(checkout) / name).resolve()
    shutil.copyfile(source, target)
    require(target.is_file() and digest(source) == digest(target),
            f"{label}: staged PDFium copy does not match the verified library")
    return target


def pdfium_runtime_pair(baseline, candidate, label):
    """Pair runtime identity while allowing one staged file per worktree."""
    if baseline is None or candidate is None:
        require(baseline == candidate, f'{label}: pdfium runtime mismatch')
        return
    require(type(baseline) is dict and type(candidate) is dict,
            f'{label}: invalid pdfium runtime record')
    for runtime in (baseline, candidate):
        require(set(runtime) == {'path', 'required'},
                f'{label}: invalid pdfium runtime record')
        require(type(runtime['path']) is str and runtime['path'].strip(),
                f'{label}: invalid pdfium runtime path')
        require(runtime['required'] is True,
                f'{label}: pdfium smoke did not require the staged library')
    _, baseline_name = report_path_parts(baseline['path'])
    _, candidate_name = report_path_parts(candidate['path'])
    require(baseline_name == candidate_name, f'{label}: pdfium runtime mismatch')
    for runtime, name in ((baseline, baseline_name), (candidate, candidate_name)):
        module = report_path_module(runtime['path'])
        expected = (PDFIUM_LIBRARY_NAMES['win32'] if module is ntpath else
                    PDFIUM_LIBRARY_NAMES['linux'])
        require(name == expected, f'{label}: pdfium runtime mismatch')


def compare_output(baseline, candidate, label):
    for key in ('width', 'height', 'decoded_rgb_sha256'):
        # Records without a pixel digest (for example passthrough outputs) are
        # paired on dimensions only; a digest present on one side is mandatory.
        require(baseline.get(key) == candidate.get(key), f'{label}: output {key} mismatch')


def paired_records(baseline, candidate, label):
    """Fail closed instead of comparing records from different experiments."""
    require(identity_pair(baseline['correctness']['identity'],
                          candidate['correctness']['identity']), f'{label}: identity mismatch')
    pdfium_runtime_pair(baseline.get('pdfium_runtime'),
                        candidate.get('pdfium_runtime'), label)
    left = {item['filename']: item for item in baseline['correctness']['fixtures']}
    right = {item['filename']: item for item in candidate['correctness']['fixtures']}
    require(set(left) == set(right), f'{label}: input set mismatch')
    for filename in sorted(left):
        before, after = left[filename], right[filename]
        require(before['sha256'] == after['sha256']
                and before['size_bytes'] == after['size_bytes'], f'{label}: input pin mismatch')
        compare_output(before['output'], after['output'], f'{label}: {filename}')

    before = {item['operation']: item for item in baseline['timings']}
    after = {item['operation']: item for item in candidate['timings']}
    require(set(before) == set(after), f'{label}: operation set mismatch')
    pairs = []
    for operation in sorted(before):
        first, second = before[operation], after[operation]
        require(first['input'] == second['input'], f'{label}: {operation} input mismatch')
        require(type(first.get('uses_ffmpeg')) is bool and type(second.get('uses_ffmpeg')) is bool
                and first['uses_ffmpeg'] == second['uses_ffmpeg'],
                f'{label}: {operation} uses_ffmpeg mismatch')
        require(identity_pair(first['identity'], second['identity']),
                f'{label}: {operation} identity mismatch')
        compare_output(first['output'], second['output'], f'{label}: {operation}')
        for key in ('unit', 'warmup_iterations', 'sample_count'):
            require(first['timing'][key] == second['timing'][key],
                    f'{label}: {operation} timing budget mismatch')
        if 'rounds' in first['timing'] or 'rounds' in second['timing']:
            require(first['timing'].get('rounds') == second['timing'].get('rounds') == ROUNDS,
                    f'{label}: {operation} round budget mismatch')
        b, c = first['timing']['median'], second['timing']['median']
        require(type(b) is int and type(c) is int and b >= 0 and c >= 0,
                f'{label}: {operation} invalid median')
        baseline_samples = first['timing'].get('samples_ns')
        candidate_samples = second['timing'].get('samples_ns')
        require(type(baseline_samples) is list and type(candidate_samples) is list
                and len(baseline_samples) == first['timing']['sample_count']
                and len(candidate_samples) == second['timing']['sample_count'],
                f'{label}: {operation} incomplete chronological samples')
        baseline_medians = first['timing'].get('round_medians_ns')
        candidate_medians = second['timing'].get('round_medians_ns')
        if baseline_medians is None and candidate_medians is None:
            # Raw per-round consistency check: a single 15-sample block has no
            # pooled round medians yet; the return value is discarded.
            pairs.append(dict(operation=operation, input=first['input'],
                              output_dimensions=[first['output'].get('width'),
                                                 first['output'].get('height')],
                              baseline_median_ns=b, candidate_median_ns=c,
                              candidate_minus_baseline_ns=c - b,
                              round_deltas_ns=[], balanced_delta_sums_ns=[]))
            continue
        require(type(baseline_medians) is list and len(baseline_medians) == ROUNDS
                and all(type(value) is int and value >= 0 for value in baseline_medians),
                f'{label}: {operation} invalid baseline round medians')
        require(type(candidate_medians) is list and len(candidate_medians) == ROUNDS
                and all(type(value) is int and value >= 0 for value in candidate_medians),
                f'{label}: {operation} invalid candidate round medians')
        for index in range(ROUNDS):
            for samples, medians, side in (
                    (baseline_samples, baseline_medians, 'baseline'),
                    (candidate_samples, candidate_medians, 'candidate')):
                chunk = samples[index * BLOCK_SAMPLES:(index + 1) * BLOCK_SAMPLES]
                require(len(chunk) == BLOCK_SAMPLES,
                        f'{label}: {operation} invalid round block size')
                require(medians[index] == percentile(sorted(chunk), 50),
                        f'{label}: {operation} {side} round median mismatch')
        round_deltas = [candidate - baseline
                        for baseline, candidate in zip(baseline_medians, candidate_medians)]
        balanced = [round_deltas[index] + round_deltas[index + 1]
                    for index in range(0, ROUNDS, 2)]
        pairs.append(dict(operation=operation, input=first['input'],
                          output_dimensions=[first['output'].get('width'), first['output'].get('height')],
                          baseline_median_ns=b, candidate_median_ns=c,
                          candidate_minus_baseline_ns=c - b,
                          round_deltas_ns=round_deltas,
                          balanced_delta_sums_ns=balanced))
    return pairs


def identity_schema_matches(baseline_section, candidate_section):
    """True only when both sections use the v2 preview identity schema.

    The correctness identity and every timing identity on both sides must carry
    ``identity_schema == IDENTITY_SCHEMA``. PDFium runtime lines are not required
    here (the J2K smoke has none); strict pdfium_runtime equality stays inside
    paired_records().
    """
    for section in (baseline_section, candidate_section):
        if not isinstance(section, dict):
            return False
        correctness = section.get("correctness")
        if not isinstance(correctness, dict):
            return False
        identity = correctness.get("identity")
        if not isinstance(identity, dict):
            return False
        if identity.get("identity_schema") != IDENTITY_SCHEMA:
            return False
        timings = section.get("timings")
        if not isinstance(timings, list) or not timings:
            return False
        for item in timings:
            if not isinstance(item, dict):
                return False
            timing_identity = item.get("identity")
            if not isinstance(timing_identity, dict):
                return False
            if timing_identity.get("identity_schema") != IDENTITY_SCHEMA:
                return False
    return True


def mark_harness_override(report, harness_revision):
    """Label a staged-harness-override report diagnostic; normal reports untouched.

    The override can stage exactly the candidate harness, so digests alone
    cannot keep such a report out of the release gate; the marker (and the
    harness_revision field, which the verifier also rejects) makes it
    permanently ineligible, fail-closed.
    """
    require(type(report) is dict, 'invalid report for harness marking')
    if harness_revision is None:
        return report
    marked = dict(report)
    marked['harness_revision'] = harness_revision
    marked['diagnostic_control'] = HARNESS_OVERRIDE_MARKER
    marked['gate_eligible'] = False
    marked['limits'] = (report.get('limits', '')
                        + ' Harness-override diagnostic: staged examples come from '
                          'harness_revision, not the candidate; never release-gate evidence.')
    return marked


def mark_aa_control(report, enabled):
    """Label a same-revision control report diagnostic; normal reports are untouched.

    An A/A control runs the identical measurement with baseline and candidate
    pinned to the same revision. The marker keeps such a report from ever
    satisfying the release gate; the verifier rejects marked reports fail-closed.
    """
    require(type(report) is dict, 'invalid report for control marking')
    if not enabled:
        return report
    marked = dict(report)
    marked['diagnostic_control'] = AA_CONTROL_MARKER
    marked['gate_eligible'] = False
    marked['limits'] = (report.get('limits', '')
                        + ' A/A same-revision control: baseline and candidate are the same build; '
                          'diagnostic noise-floor only, never release-gate evidence.')
    return marked


def mark_positive_control(report, enabled):
    """Label a same-revision positive-control report diagnostic; never gate evidence.

    The candidate helper injects a deterministic slowdown inside the measured
    interval. The marker keeps such a report from ever satisfying the release
    gate; the verifier rejects marked reports fail-closed. Detection is
    verified separately via the existing equivalence analysis.
    """
    require(type(report) is dict, 'invalid report for control marking')
    if not enabled:
        return report
    marked = dict(report)
    marked['diagnostic_control'] = POSITIVE_CONTROL_MARKER
    marked['gate_eligible'] = False
    marked['limits'] = (report.get('limits', '')
                        + ' Positive control: candidate injects a deterministic '
                          f'{POSITIVE_SLOWDOWN_NS}ns sleep inside the measured interval; '
                          'diagnostic only, never release-gate evidence.')
    return marked


def sampler_build_command():
    """Cargo build for the persistent same-operation sampler helper."""
    return ['cargo', 'build', '--release', '--locked', '-p', 'iris-thumb-preview',
            '--example', 'preview_corpus_smoke']


def sampler_binary_path(checkout):
    name = ('preview_corpus_smoke.exe' if sys.platform == 'win32'
            else 'preview_corpus_smoke')
    return Path(checkout) / 'target' / 'release' / 'examples' / name


def parse_hevc_phases(text, label):
    """Parse the single report-only HEVC phase record from helper stdout."""
    lines = [line for line in text.splitlines() if line.startswith(HEVC_PHASES_MARKER)]
    require(len(lines) == 1, f'{label}: expected exactly one HEVC phases record')
    try:
        record = json.loads(lines[0][len(HEVC_PHASES_MARKER):])
    except json.JSONDecodeError as error:
        raise ValueError(f'{label}: invalid HEVC phases JSON') from error
    require(type(record) is dict, f'{label}: invalid HEVC phases record')
    for key in ('iterations',) + HEVC_PHASE_KEYS + ('source_width', 'source_height',
                                                    'source_format', 'output_bytes'):
        require(key in record, f'{label}: missing HEVC phases key {key}')
    require(type(record['iterations']) is int and record['iterations'] == 30,
            f'{label}: invalid HEVC phases iteration count')
    for key in HEVC_PHASE_KEYS:
        require(type(record[key]) is int and record[key] >= 0,
                f'{label}: invalid HEVC phases timing for {key}')
    require(type(record['source_width']) is int and record['source_width'] > 0
            and type(record['source_height']) is int and record['source_height'] > 0,
            f'{label}: invalid HEVC phases dimensions')
    require(type(record['source_format']) is str and record['source_format'].strip(),
            f'{label}: invalid HEVC phases pixel format')
    require(type(record['output_bytes']) is int and record['output_bytes'] > 0,
            f'{label}: invalid HEVC phases output size')
    return record


def hevc_phases_slowdown_ns(environ=None):
    """Candidate-side library-only slowdown control value in nanoseconds.

    Mirrors the harness parser (blank/unset is zero, otherwise a decimal
    u64); the producer validates fail-closed before building so a malformed
    control cannot silently cancel or distort the residual.
    """
    raw = (os.environ if environ is None else environ).get(
        HEVC_PHASES_SLOWDOWN_ENV)
    if raw is None or not raw.strip():
        return 0
    text = raw.strip()
    require(re.fullmatch(r'[0-9]+', text) is not None,
            'invalid hevc-phases slowdown value')
    value = int(text)
    require(value <= 2 ** 64 - 1, 'invalid hevc-phases slowdown value')
    return value


def hevc_phase_envs(baseline_env, candidate_env):
    """Side environments for hevc-phases: the control sleeps candidate-side only.

    cargo_env copies the producer environment into both sides, which would
    inject the library-interval sleep into baseline too; the two sleeps then
    cancel in the candidate-minus-baseline subtraction and the residual
    would show nothing. Strip the control from the baseline side so a set
    value lands entirely in unattributed_ns end-to-end.
    """
    baseline_env = dict(baseline_env)
    baseline_env.pop(HEVC_PHASES_SLOWDOWN_ENV, None)
    return dict(baseline=baseline_env, candidate=dict(candidate_env))


def build_hevc_phases_report(baseline_sha, candidate_sha, baseline_phases, candidate_phases,
                             library_slowdown_ns=0):
    """Assemble the report-only HEVC phase-attribution diagnostic."""
    require(type(baseline_phases) is dict and type(candidate_phases) is dict,
            'hevc-phases: invalid phase records')
    for key in ('source_width', 'source_height', 'source_format', 'output_bytes'):
        require(baseline_phases.get(key) == candidate_phases.get(key),
                f'hevc-phases: {key} mismatch')
    for key in ('iterations',) + HEVC_PHASE_KEYS:
        require(type(baseline_phases.get(key)) is int
                and type(candidate_phases.get(key)) is int,
                f'hevc-phases: invalid phase timing for {key}')
    delta = {key: candidate_phases[key] - baseline_phases[key] for key in HEVC_PHASE_KEYS}
    phase_delta_sum_ns = sum(delta[key] for key in HEVC_PHASE_KEYS if key != 'library_ns')
    library_delta_ns = delta['library_ns']
    unattributed_ns = library_delta_ns - phase_delta_sum_ns
    return dict(
        schema=HEVC_PHASES_SCHEMA,
        diagnostic_only=True,
        gate_eligible=False,
        source_revision=dict(baseline=baseline_sha, candidate=candidate_sha),
        baseline=dict(baseline_phases),
        candidate=dict(candidate_phases),
        delta_ns=delta,
        phase_delta_sum_ns=phase_delta_sum_ns,
        library_delta_ns=library_delta_ns,
        unattributed_ns=unattributed_ns,
        library_slowdown_ns=library_slowdown_ns,
        limits=('Report-only HEVC phase-attribution diagnostic; never release-gate evidence. '
                'Sequential per-side loops (2 warmups + 30 measured), not paired interleaving. '
                'Replica phases are shared harness code compiled into each side\'s helper '
                '(not per-revision product implementations), so they attribute replica '
                'demux/decode/scale/repack/encode work and its per-binary codegen/layout '
                'effects only. Work present only in the real product path (e.g. product '
                'input setup) is captured by unattributed_ns (library delta minus replica '
                'phase-delta sum). The replica runs immediately before each product '
                'call in the same iteration (sequential warm-up the direct sampler '
                'does not have), so this report is descriptive only: the '
                'IRIS_HEVC_PHASES_SLOWDOWN_NS control (injected on the candidate side only, '
                'sleeping inside the library interval, recorded as '
                'library_slowdown_ns) checks the residual arithmetic when non-zero; '
                'at zero it validates nothing about this draw. Replica scale via '
                'the ffmpeg-next wrapper with null '
                'filters and BILINEAR, equivalent to the product raw scaler.'),
    )


def build_sampler_helper(checkout, toolchain, label):
    """Build the sampler helper once; both helpers stay alive for collection."""
    env = os.environ.copy()
    env.pop(FAULT_ENV, None)
    env.pop(SLOWDOWN_ENV, None)
    if toolchain is not None:
        env['RUSTUP_TOOLCHAIN'] = toolchain
    run(sampler_build_command(), checkout, env, label)
    binary = sampler_binary_path(checkout)
    require(binary.is_file(), f'{label}: sampler helper binary is missing')
    return binary


class SamplerReadTimeout(TimeoutError):
    """A persistent helper failed to return one bounded protocol line."""


class SamplerStdoutReader:
    """Read bounded protocol lines off-thread so callers can enforce a timeout."""

    def __init__(self, stream):
        self.stream = stream
        self.lines = queue.Queue(maxsize=SAMPLER_STDOUT_QUEUE_LINES)
        self.overflow = threading.Event()
        self.thread = threading.Thread(target=self._read, daemon=True,
                                       name='iris-parity-stdout')
        self.thread.start()

    def _put(self, value):
        try:
            self.lines.put_nowait(value)
        except queue.Full:
            self.overflow.set()
            return False
        return True

    def _read(self):
        try:
            source = self.stream.buffer
            while True:
                raw = source.readline(MAX_COMMAND_BYTES + 1)
                if not raw:
                    break
                if len(raw) > MAX_COMMAND_BYTES:
                    self._put(ValueError('sampler line exceeds budget'))
                    break
                if not raw.endswith(b'\n'):
                    self._put(ValueError('sampler line is not newline-terminated'))
                    break
                if not self._put(raw.decode('utf-8')):
                    break
        except BaseException as error:
            self._put(error)
        finally:
            self._put(None)

    def readline(self, timeout):
        if self.overflow.is_set():
            raise ValueError('sampler stdout exceeded its bounded queue')
        try:
            line = self.lines.get(timeout=timeout)
        except queue.Empty as error:
            if self.overflow.is_set():
                raise ValueError('sampler stdout exceeded its bounded queue') from error
            raise SamplerReadTimeout(
                f'no sampler response within {timeout}s') from error
        if self.overflow.is_set():
            raise ValueError('sampler stdout exceeded its bounded queue')
        if isinstance(line, BaseException):
            raise ValueError(str(line)) from line
        return line or ''


class SamplerStderrDrain:
    """Continuously drain stderr while retaining only a bounded prefix."""

    def __init__(self, stream):
        self.stream = stream
        self.captured = bytearray()
        self.truncated = False
        self.lock = threading.Lock()
        self.thread = threading.Thread(target=self._drain, daemon=True,
                                       name='iris-parity-stderr')
        self.thread.start()

    def _drain(self):
        source = self.stream.buffer
        try:
            while True:
                chunk = source.read1(SAMPLER_STDERR_CHUNK_BYTES)
                if not chunk:
                    return
                with self.lock:
                    remaining = MAX_ERROR_BYTES - len(self.captured)
                    if remaining > 0:
                        self.captured.extend(chunk[:remaining])
                    if len(chunk) > remaining:
                        self.truncated = True
        except (OSError, ValueError):
            return

    def excerpt(self):
        with self.lock:
            excerpt = bytes(self.captured).decode('utf-8', errors='replace')
            truncated = self.truncated
        if truncated:
            excerpt += ' [stderr truncated]'
        return excerpt


def attach_sampler_readers(process):
    # Drain stderr first: a child may fill that pipe before it emits stdout.
    process.sampler_stderr_drain = SamplerStderrDrain(process.stderr)
    process.sampler_stdout_reader = SamplerStdoutReader(process.stdout)


def sampler_stderr_context(process):
    drain = getattr(process, 'sampler_stderr_drain', None)
    excerpt = drain.excerpt() if drain is not None else ''
    return f'; stderr: {excerpt!r}' if excerpt else ''


def read_sampler_line(process, label):
    reader = getattr(process, 'sampler_stdout_reader', None)
    if reader is None:
        # Lightweight fake process used by unit tests; real helpers always use
        # the bounded reader installed immediately after Popen.
        line = process.stdout.readline()
    else:
        try:
            line = reader.readline(SAMPLER_IO_SECONDS)
        except SamplerReadTimeout as error:
            raise SamplerReadTimeout(
                f'{label}: sampler read timed out after {SAMPLER_IO_SECONDS}s') from error
        except Exception as error:
            raise ValueError(f'{label}: sampler stdout failed: {error}'
                             f'{sampler_stderr_context(process)}') from error
    require(type(line) is str and line.strip(),
            f'{label}: sampler terminated early{sampler_stderr_context(process)}')
    require(len(line.encode()) <= MAX_COMMAND_BYTES,
            f'{label}: sampler line exceeds budget')
    return line.strip()


def parse_sampler_json(payload, label):
    try:
        record = json.loads(payload)
    except json.JSONDecodeError as error:
        raise ValueError(f'{label}: invalid sampler JSON') from error
    require(type(record) is dict, f'{label}: invalid sampler record')
    return record


def validate_sampler_startup(corpus_correctness, j2k_correctness, pdfium_runtime,
                             sha, pdfium_library, label):
    require(corpus_correctness.get('record') == 'iris.preview_correctness.v1'
            and corpus_correctness.get('passed') is True,
            f'{label}: invalid sampler corpus correctness')
    require(j2k_correctness.get('record') == 'iris.preview_correctness.v1'
            and j2k_correctness.get('passed') is True,
            f'{label}: invalid sampler J2K correctness')
    identity = corpus_correctness.get('identity')
    require(type(identity) is dict
            and identity.get('identity_schema') == IDENTITY_SCHEMA,
            f'{label}: invalid sampler identity')
    require(j2k_correctness.get('identity') == identity,
            f'{label}: sampler identity mismatch')
    require(identity.get('source_revision') == sha,
            f'{label}: sampler source revision mismatch')
    pins = pinned_corpus_fixtures()
    fixtures = corpus_correctness.get('fixtures')
    require(type(fixtures) is list and fixtures,
            f'{label}: sampler corpus fixtures missing')
    seen = {}
    for fixture in fixtures:
        require(type(fixture) is dict, f'{label}: invalid sampler fixture')
        filename = fixture.get('filename')
        require(type(filename) is str and filename not in seen,
                f'{label}: invalid sampler fixture filename')
        seen[filename] = fixture
    require(set(seen) == set(pins),
            f'{label}: sampler fixture coverage mismatch')
    for filename, (sha256, size) in pins.items():
        fixture = seen[filename]
        require(fixture.get('sha256') == sha256
                and fixture.get('size_bytes') == size,
                f'{label}: sampler fixture pin mismatch for {filename}')
        require(type(fixture.get('output')) is dict,
                f'{label}: sampler fixture output missing for {filename}')
    j2k_fixtures = j2k_correctness.get('fixtures')
    require(type(j2k_fixtures) is list and len(j2k_fixtures) == 1,
            f'{label}: sampler J2K fixtures missing')
    j2k_fixture = j2k_fixtures[0]
    require(j2k_fixture.get('filename') == FIXTURE
            and j2k_fixture.get('sha256') == FIXTURE_SHA256
            and j2k_fixture.get('size_bytes') == FIXTURE_SIZE,
            f'{label}: sampler J2K pin mismatch')
    if pdfium_library is not None:
        require(pdfium_runtime is not None,
                f'{label}: sampler emitted no PDFium runtime record')
    else:
        require(pdfium_runtime is None,
                f'{label}: unexpected sampler PDFium runtime record')
    return identity


def start_sampler(checkout, binary, corpus, fixture, sha, pdfium_library,
                  slowdown_ns, toolchain, label):
    """Spawn one persistent helper and validate its startup records."""
    env = cargo_env(sha, WARMUPS_PER_BLOCK, SAMPLES_PER_SIDE,
                    pdfium_library, toolchain)
    env.pop(FAULT_ENV, None)
    if slowdown_ns:
        require(type(slowdown_ns) is int and slowdown_ns > 0,
                f'{label}: invalid slowdown')
        env[SLOWDOWN_ENV] = str(slowdown_ns)
    else:
        env.pop(SLOWDOWN_ENV, None)
    process = subprocess.Popen(
        [str(binary), str(corpus), SAMPLER_MODE, str(fixture)],
        cwd=str(checkout), env=env,
        stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        stderr=subprocess.PIPE, text=True, bufsize=1)
    try:
        attach_sampler_readers(process)
        line = read_sampler_line(process, label)
        require(line.startswith(SAMPLER_CORPUS_MARKER),
                f'{label}: expected sampler corpus correctness')
        corpus_correctness = parse_sampler_json(
            line[len(SAMPLER_CORPUS_MARKER):], label)
        line = read_sampler_line(process, label)
        require(line.startswith(SAMPLER_J2K_MARKER),
                f'{label}: expected sampler J2K correctness')
        j2k_correctness = parse_sampler_json(
            line[len(SAMPLER_J2K_MARKER):], label)
        line = read_sampler_line(process, label)
        pdfium_runtime = None
        if line.startswith('PREVIEW_PDFIUM_RUNTIME '):
            pdfium_runtime = parse_sampler_json(
                line[len('PREVIEW_PDFIUM_RUNTIME '):], label)
            line = read_sampler_line(process, label)
        require(line == SAMPLER_READY,
                f'{label}: expected sampler ready')
        if pdfium_library is not None:
            pdfium_runtime = canonical_pdfium_runtime(
                pdfium_runtime, pdfium_library, label)
        identity = validate_sampler_startup(
            corpus_correctness, j2k_correctness, pdfium_runtime,
            sha, pdfium_library, label)
        return process, dict(
            corpus_correctness=corpus_correctness,
            j2k_correctness=j2k_correctness,
            pdfium_runtime=pdfium_runtime,
            identity=identity)
    except BaseException as error:
        details = sampler_stderr_context(process)
        try:
            terminate_sampler(process, f'{label} startup cleanup')
        except Exception as cleanup_error:
            if hasattr(error, 'add_note'):
                error.add_note(f'sampler startup cleanup failed: {cleanup_error}')
        if details and hasattr(error, 'add_note'):
            error.add_note(details.lstrip('; '))
        raise


def abort_sampler_after_error(process, label, error):
    try:
        terminate_sampler(process, label)
    except Exception as cleanup_error:
        if hasattr(error, 'add_note'):
            error.add_note(f'sampler cleanup failed: {cleanup_error}')


def sampler_request(process, operation, label):
    require(operation in SAMPLER_OPERATIONS,
            f'{label}: unknown sampler operation')
    try:
        process.stdin.write(operation + '\n')
        process.stdin.flush()
    except (BrokenPipeError, OSError) as error:
        failure = ValueError(f'{label}: sampler request failed')
        abort_sampler_after_error(
            process, f'{label} write cleanup', failure)
        raise failure from error
    try:
        line = read_sampler_line(process, label)
        require(line.startswith(SAMPLER_SAMPLE_MARKER),
                f'{label}: expected sampler sample')
        parts = line[len(SAMPLER_SAMPLE_MARKER):].split()
        require(len(parts) == 2 and parts[0] == operation,
                f'{label}: sampler operation mismatch')
        require(re.fullmatch(r'[0-9]+', parts[1]) is not None,
                f'{label}: invalid sampler elapsed')
        elapsed = int(parts[1])
        require(elapsed >= 0, f'{label}: invalid sampler elapsed')
        return elapsed
    except SamplerReadTimeout as error:
        details = sampler_stderr_context(process)
        abort_sampler_after_error(
            process, f'{label} timeout cleanup', error)
        raise ValueError(f'{error}{details}') from error
    except Exception as error:
        abort_sampler_after_error(
            process, f'{label} protocol cleanup', error)
        raise


def close_sampler_streams(process):
    readers = (getattr(process, 'sampler_stdout_reader', None),
               getattr(process, 'sampler_stderr_drain', None))
    for reader in readers:
        if reader is not None:
            reader.thread.join(timeout=SAMPLER_THREAD_JOIN_SECONDS)
    for stream in (process.stdin, process.stdout, process.stderr):
        try:
            stream.close()
        except Exception:
            pass
    for reader in readers:
        if reader is not None and reader.thread.is_alive():
            reader.thread.join(timeout=SAMPLER_THREAD_JOIN_SECONDS)


def terminate_sampler(process, label):
    try:
        if process.poll() is None:
            try:
                process.kill()
            except ProcessLookupError:
                pass
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired as error:
            raise ValueError(f'{label}: sampler could not be reaped') from error
    finally:
        close_sampler_streams(process)


def stop_sampler(process, label):
    try:
        if process.poll() is None:
            try:
                process.stdin.write(SAMPLER_QUIT + '\n')
                process.stdin.flush()
            except (BrokenPipeError, OSError):
                pass
        try:
            process.stdin.close()
        except (BrokenPipeError, OSError):
            pass
        try:
            code = process.wait(timeout=COMMAND_SECONDS)
        except subprocess.TimeoutExpired as error:
            try:
                process.kill()
            except ProcessLookupError:
                pass
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired as reap_error:
                raise ValueError(f'{label}: timed-out sampler could not be reaped') from reap_error
            raise ValueError(f'{label}: sampler did not stop within {COMMAND_SECONDS}s') from error
        require(code == 0,
                f'{label}: sampler exited with {code}{sampler_stderr_context(process)}')
    finally:
        close_sampler_streams(process)


def collect_sampler_pairs(baseline_process, candidate_process, label):
    """Interleave SAME-operation requests B/C then C/B across 16x15 pairs.

    Warmups (2 per side per operation) are discarded. Every round requests
    each operation fifteen times from each side in the round's declared order,
    so each side contributes 240 chronological samples per operation.
    """
    pairs = {operation: dict(baseline=[], candidate=[])
             for operation in SAMPLER_OPERATIONS}
    processes = dict(baseline=baseline_process, candidate=candidate_process)
    for operation in SAMPLER_OPERATIONS:
        for order in ROUND_ORDER[:WARMUPS_PER_BLOCK]:
            for side in order:
                sampler_request(processes[side], operation,
                                f'{label} {side} warmup {operation}')
    for number, order in enumerate(ROUND_ORDER, 1):
        require(set(order) == {'baseline', 'candidate'},
                f'{label}: invalid sampler round order')
        if number > 1:
            require(list(order) != list(ROUND_ORDER[number - 2]),
                    f'{label}: sampler rounds must alternate order')
        for operation in SAMPLER_OPERATIONS:
            for _ in range(BLOCK_SAMPLES):
                for side in order:
                    elapsed = sampler_request(
                        processes[side], operation,
                        f'{label} round {number} {side} {operation}')
                    pairs[operation][side].append(elapsed)
    for operation in SAMPLER_OPERATIONS:
        for side in ('baseline', 'candidate'):
            require(len(pairs[operation][side]) == SAMPLES_PER_SIDE,
                    f'{label}: {operation} {side} sample count mismatch')
    return pairs


def sampler_timing_record(operation, filename, input_pin, output, identity,
                          samples, label):
    require(len(samples) == SAMPLES_PER_SIDE,
            f'{label}: {operation} pooled sample count mismatch')
    medians = round_block_medians(samples, f'{label}: {operation}')
    stats = timing_statistics(samples, f'{label}: {operation}')
    timing = dict(unit='nanoseconds', warmup_iterations=WARMUPS_PER_BLOCK,
                  sample_count=SAMPLES_PER_SIDE, samples_ns=list(samples),
                  rounds=ROUNDS, round_medians_ns=list(medians), **stats)
    record = dict(record='iris.preview_latency.v1', operation=operation,
                  uses_ffmpeg=operation.startswith('video::'),
                  input=dict(input_pin), output=dict(output),
                  identity=identity, timing=timing,
                  paired_sampler_for=operation,
                  measurement_scope=('crate-level local-byte extraction, '
                                     'not UI/end-to-end latency')
                  if operation == J2K_OPERATION else
                  ('crate-level local-file extraction, not UI/end-to-end latency; '
                   'CR3 measures embedded-preview extraction, not sensor demosaic'),
                  comparison=('diagnostic only; pairing requires matching input, '
                              'output dimensions and build/runner/source identity'))
    if operation == 'pdf::extract_pdf_thumbnail':
        record['pdf_runtime'] = dict(
            renderer='CoreGraphics' if identity.get('target_os') == 'macos'
            else 'PDFium',
            runtime=('macOS system framework'
                     if identity.get('target_os') == 'macos'
                     else 'dynamically loaded PDFium; this diagnostic does not '
                          'establish provenance or attestation'))
        record['repeated_output_validation'] = (
            'decoded RGB equality to correctness baseline on every sample; '
            'validation excluded from timing')
        record['comparison'] = (
            'renderer-specific diagnostic only; not an FFmpeg effect or '
            'cross-platform comparison')
    if operation == J2K_OPERATION:
        record['repeated_output_validation'] = (
            'decoded RGB equality to correctness baseline on every sample; '
            'validation excluded from timing')
    return record


def build_sampler_sections(startup_baseline, startup_candidate, pairs, label):
    """Build corpus/J2K sections from persistent-helper samples.

    Startup correctness supplies inputs/outputs/identity; per-sample outputs
    were validated inside the helpers. Timing records carry the
    same-operation sampler marker and recomputed statistics.
    """
    require(set(pairs) == set(SAMPLER_OPERATIONS),
            f'{label}: sampler operation set mismatch')
    pins = pinned_corpus_fixtures()
    sections = {}
    for side, startup in (('baseline', startup_baseline),
                          ('candidate', startup_candidate)):
        corpus_correctness = startup['corpus_correctness']
        j2k_correctness = startup['j2k_correctness']
        identity = startup['identity']
        require(corpus_correctness['identity'] == identity
                and j2k_correctness['identity'] == identity,
                f'{label}: {side} sampler identity mismatch')
        outputs = {item['filename']: item['output']
                   for item in corpus_correctness['fixtures']}
        require(set(outputs) == set(pins),
                f'{label}: {side} sampler fixture mismatch')
        timings = []
        for operation in CORPUS_INPUTS:
            filename = CORPUS_INPUTS[operation]
            sha256, size = pins[filename]
            output = outputs[filename]
            require(type(output) is dict and output.get('width')
                    and output.get('height'),
                    f'{label}: {side} sampler output missing for {operation}')
            timings.append(sampler_timing_record(
                operation, filename,
                dict(filename=filename, sha256=sha256, size_bytes=size),
                output, identity, pairs[operation][side],
                f'{label}: {side} {operation}'))
        corpus = dict(correctness=corpus_correctness, timings=timings,
                      pdfium_runtime=startup['pdfium_runtime'])
        j2k_output = j2k_correctness['fixtures'][0]['output']
        j2k_timing = sampler_timing_record(
            J2K_OPERATION, FIXTURE,
            dict(filename=FIXTURE, sha256=FIXTURE_SHA256,
                 size_bytes=FIXTURE_SIZE),
            j2k_output, identity, pairs[J2K_OPERATION][side],
            f'{label}: {side} {J2K_OPERATION}')
        j2k = dict(correctness=j2k_correctness, timings=[j2k_timing],
                   pdfium_runtime=None)
        validate_exported_section(corpus, PREVIEW_OPERATIONS,
                                  f'{label}: {side} sampler corpus')
        validate_exported_section(j2k, {J2K_OPERATION},
                                  f'{label}: {side} sampler J2K')
        sections[side] = dict(corpus=corpus, j2k=j2k)
    return sections


def pairing_plan(baseline, candidate):
    """Split paired medians from legacy-schema comparisons.

    Returns ``(paired_corpus, paired_j2k, unpaired)``. Each section is decided
    independently: a schema-incompatible pair emits no paired median and gets a
    bounded reason, while a matching v2 pair still uses the strict
    paired_records() gate, which is never swallowed here.
    """
    baseline = baseline if isinstance(baseline, dict) else {}
    candidate = candidate if isinstance(candidate, dict) else {}
    unpaired = []
    paired_corpus, paired_j2k = [], None
    if identity_schema_matches(baseline.get("corpus"), candidate.get("corpus")):
        paired_corpus = paired_records(baseline["corpus"], candidate["corpus"], "corpus")
    else:
        unpaired.append(dict(section="corpus",
                             reason="identity schema mismatch: no paired median is emitted"))
    if identity_schema_matches(baseline.get("j2k"), candidate.get("j2k")):
        paired_j2k = paired_records(baseline["j2k"], candidate["j2k"], "J2K")[0]
    else:
        unpaired.append(dict(section="J2K",
                             reason="identity schema mismatch: no paired median is emitted"))
    return paired_corpus, paired_j2k, unpaired


def report_bytes(report):
    data = json.dumps(report, indent=2, sort_keys=True, allow_nan=False) + '\n'
    require(len(data.encode()) <= MAX_REPORT_BYTES, 'report exceeds byte budget')
    return data


def source_file(candidate, repo, relative):
    """Prefer the candidate checkout; allow an uncommitted candidate working tree."""
    path = candidate / relative
    if not path.is_file():
        path = repo / relative
    require(path.is_file(), f'candidate has no {relative}')
    return path


def install_file(source, checkout, relative):
    """Stage a shared file without copying it onto itself."""
    require(source.is_file(), f'missing shared file {relative}')
    destination = checkout / relative
    if source.resolve() != destination.resolve():
        shutil.copy2(source, destination)
    require(destination.is_file(), f'{checkout} has no {relative}')


def source_example(candidate, repo, name):
    return source_file(candidate, repo, EXAMPLES / name)


def install_example(source, checkout, name):
    install_file(source, checkout, EXAMPLES / name)


def stage_common_examples(repo, baseline, candidate, harness_checkout=None):
    """Share the candidate's v2 examples and build script on both sides.

    With harness_checkout, stage that revision's examples instead to isolate
    staged-harness layout effects; toolchain pinning still comes from candidate.
    """
    origin = harness_checkout if harness_checkout is not None else candidate
    sources = {name: source_example(origin, repo, name) for name in STAGED_EXAMPLES}
    sources[str(BUILD_SCRIPT)] = source_file(origin, repo, BUILD_SCRIPT)
    for checkout in (baseline, candidate):
        for name in STAGED_EXAMPLES:
            install_example(sources[name], checkout, name)
        install_file(sources[str(BUILD_SCRIPT)], checkout, BUILD_SCRIPT)
    return sources


@contextmanager
def worktree(repo, sha, scratch, name):
    path = scratch / name
    # Byte-faithful worktrees: a Windows runner's implicit CRLF conversion
    # would make the same revision hash differently across platforms.
    run(['git', '-c', 'core.autocrlf=false', '-C', repo, 'worktree',
         'add', '--detach', path, sha], ROOT,
        os.environ.copy(), f'worktree add {name}')
    try:
        yield path
    finally:
        # Remove even when a smoke fails; TemporaryDirectory cannot clean a
        # registered worktree by itself.
        subprocess.run(['git', '-C', str(repo), 'worktree', 'remove', '--force', str(path)],
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False)
        shutil.rmtree(path, ignore_errors=True)
        subprocess.run(['git', '-C', str(repo), 'worktree', 'prune'],
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False)


def pinned_toolchain(checkout):
    """Read the candidate's Rust pin so paired worktrees use one toolchain."""
    path = checkout / 'rust-toolchain.toml'
    require(path.is_file(), f'{checkout}: rust-toolchain.toml is missing')
    with path.open('rb') as handle:
        data = tomllib.load(handle)
    channel = data.get('toolchain', {}).get('channel')
    require(isinstance(channel, str) and bool(channel),
            f'{checkout}: rust-toolchain.toml has no channel')
    return channel


def cargo_env(sha, warmups, samples, pdfium_library=None, toolchain=None):
    env = os.environ.copy()
    env.pop(FAULT_ENV, None)
    env.update(IRIS_PREVIEW_LATENCY_WARMUPS=str(warmups),
               IRIS_PREVIEW_LATENCY_SAMPLES=str(samples), GITHUB_SHA=sha)
    if pdfium_library is not None:
        env[PDFIUM_REQUIRE_ENV] = str(Path(pdfium_library).resolve())
    if toolchain is not None:
        # A baseline worktree may pin an older toolchain; pairing requires both
        # sides to run with the candidate's pin, not a relaxed identity check.
        env['RUSTUP_TOOLCHAIN'] = toolchain
    return env


def cargo_example_command(example, argument):
    """Build a Cargo run using the example target name, not its source file name."""
    require(example.endswith('.rs') and '/' not in example and WINDOWS_SEPARATOR not in example,
            f'invalid example source name {example}')
    return ['cargo', 'run', '--release', '--locked', '-p', 'iris-thumb-preview',
            '--example', example[:-3], '--', argument]


def hevc_control(text, corpus, sha, name, label):
    control = parse_records(text, {HEVC_OPERATION}, label, probe=True)
    correct = control['correctness']
    require(correct.get('scope') == name, f'{label}: incorrect HEVC control scope')
    record, = control['timings']
    reference = next(t for t in corpus['timings'] if t['operation'] == HEVC_OPERATION)
    identity = corpus['correctness']['identity']
    require(control['pdfium_runtime'] is None and identity['source_revision'] == sha
            and identity == reference['identity'] == correct['identity'] == record['identity'],
            f'{label}: HEVC control runtime or identity mismatch')
    digest, size = pinned_corpus_fixtures()['hevc.mp4']
    pin = dict(filename='hevc.mp4', sha256=digest, size_bytes=size)
    output = dict(width=256, height=144, format='jpeg', source='PartialDecode')
    fixtures = [f for f in corpus['correctness']['fixtures'] if f['filename'] == 'hevc.mp4']
    require(correct['fixtures'] == fixtures == [dict(pin, output=output)]
            and record['input'] == reference['input'] == pin
            and record['uses_ffmpeg'] is reference['uses_ffmpeg'] is True
            and record['output'] == reference['output']
            and all(record['output'].get(k) == v for k, v in output.items()),
            f'{label}: HEVC control input or output mismatch')
    for item in (record, reference):
        timing = item['timing']
        require(timing['unit'] == 'nanoseconds' and timing['sample_count'] == BLOCK_SAMPLES
                and timing['warmup_iterations'] == WARMUPS_PER_BLOCK,
                f'{label}: HEVC timing budget mismatch')
    return control


def smoke(checkout, example, argument, env, label, pdfium_library=None):
    # The report-only paired timing uses the persistent same-operation sampler
    # (no per-block processes). This sequential smoke serves the Linux
    # fault-probe diagnostic only.
    command = cargo_example_command(example, argument)
    probe = FAULT_ENV in env
    require(probe or example == HARNESS,
            f'{label}: sequential smoke is probe/J2K only')
    text, _ = run(command, checkout, env, label)
    text, *controls = re.split(r'^PREVIEW_HEVC_CONTROL', text, flags=re.MULTILINE)
    names = HEVC_CONTROLS if probe else ()
    require(len(controls) == len(names) and 'PREVIEW_ISOLATED_HEVC' not in text,
            f'{label}: missing or unexpected HEVC controls')
    parsed = parse_records(text, PREVIEW_OPERATIONS if example == CORPUS_HARNESS
                           else {J2K_OPERATION}, label, probe=probe)
    for name, section in zip(names, controls):
        marker, _, body = section.partition('\n')
        require(marker == f' {name}', f'{label}: expected HEVC control {name}')
        parsed[name] = hevc_control(body, parsed, env['GITHUB_SHA'], name, f'{label} {name}')
    if pdfium_library is not None:
        require(example == CORPUS_HARNESS, f'{label}: staged PDFium library outside corpus smoke')
        require(parsed['pdfium_runtime'] is not None,
                f'{label}: corpus smoke emitted no PDFium runtime record')
        parsed['pdfium_runtime'] = canonical_pdfium_runtime(
            parsed['pdfium_runtime'], pdfium_library, label)
    return parsed


def measure_round(number, order, checkouts, shas, libraries, corpus, fixture,
                  warmups, samples_per_block, toolchain=None, probe=False):
    """Run the full corpus and J2K smokes for both sides in this round's order."""
    collected = {}
    for side in order:
        label = f'round {number} {side}'
        env = cargo_env(shas[side], warmups, samples_per_block, libraries[side],
                        toolchain)
        corpus_env = {**env, FAULT_ENV: '1'} if probe else env
        collected[side] = dict(
            corpus=smoke(checkouts[side], CORPUS_HARNESS, corpus, corpus_env,
                         f'{label} corpus smoke', libraries[side]),
            j2k=smoke(checkouts[side], HARNESS, fixture, env, f'{label} J2K smoke'),
        )
        if probe:
            for name in HEVC_CONTROLS:
                collected[side][name] = collected[side]['corpus'].pop(name)
    return collected


def pool_round_sections(rounds, side, name, operations, label):
    """Pool one side's chronological samples from all rounds into one section."""
    require(type(rounds) is list and len(rounds) == ROUNDS
            and all(type(item) is dict and side in item for item in rounds),
            f'{label}: missing {side} measurement rounds')
    first = rounds[0][side][name]
    for index, item in enumerate(rounds[1:], 2):
        # Every round repeats the same identity, input and output validation;
        # a divergent round fails closed instead of being silently dropped.
        paired_records(first, item[side][name], f'{label} round {index}')
    section = copy.deepcopy(first)
    if 'hevc_page_faults' in first:
        section['hevc_page_faults'] = [item[side][name]['hevc_page_faults'] for item in rounds]
    pooled = {record['operation']: record['timing'] for record in section['timings']}
    require(set(pooled) == set(operations), f'{label}: timing operation set mismatch')
    for timing in pooled.values():
        timing['samples_ns'] = []
        timing['round_medians_ns'] = []
    for item in rounds:
        observed = {record['operation']: record['timing']
                    for record in item[side][name]['timings']}
        require(set(observed) == set(pooled), f'{label}: round operation set mismatch')
        for operation, timing in observed.items():
            samples = timing.get('samples_ns')
            require(type(samples) is list and len(samples) == BLOCK_SAMPLES,
                    f'{label}: {operation} round sample budget mismatch')
            pooled[operation]['samples_ns'].extend(samples)
            pooled[operation]['round_medians_ns'].append(
                percentile(sorted(samples), 50))
    for operation, timing in pooled.items():
        samples = timing['samples_ns']
        require(len(samples) == SAMPLES_PER_SIDE,
                f'{label}: {operation} pooled sample count mismatch')
        require(len(timing['round_medians_ns']) == ROUNDS,
                f'{label}: {operation} pooled round median count mismatch')
        require(timing['round_medians_ns'] == round_block_medians(
            samples, f'{label}: {operation}'),
            f'{label}: {operation} pooled round median mismatch')
        timing['sample_count'] = SAMPLES_PER_SIDE
        timing['rounds'] = ROUNDS
        timing.update(timing_statistics(samples, f'{label}: {operation}'))
    return section


# Positive-control detection uses the shared computation in
# scripts/release-parity.py (positive_control_outcomes) via
# positive_detection_outcomes/require_positive_detection above; no local
# bound computation is kept here.


def collect_with_binaries(checkouts, binaries, shas, libraries, corpus, fixture,
                          toolchain, slowdown_candidate_ns, label):
    """One bounded collection with both prebuilt helpers alive."""
    slowdowns = dict(baseline=0, candidate=slowdown_candidate_ns)
    processes, startups = {}, {}
    failure = None
    try:
        for side in ('baseline', 'candidate'):
            processes[side], startups[side] = start_sampler(
                checkouts[side], binaries[side], corpus, fixture, shas[side],
                libraries[side], slowdowns[side], toolchain, f'{side} sampler')
        pairs = collect_sampler_pairs(
            processes['baseline'], processes['candidate'], label)
    except BaseException as error:
        failure = error
    stop_errors = []
    for side, process in processes.items():
        try:
            stop_sampler(process, f'{side} sampler')
        except BaseException as error:
            stop_errors.append((side, error))
    if failure is not None:
        for side, error in stop_errors:
            if hasattr(failure, 'add_note'):
                failure.add_note(f'{side} sampler stop failed: {error}')
        raise failure.with_traceback(failure.__traceback__)
    if stop_errors:
        side, error = stop_errors[0]
        raise ValueError(f'{side} sampler stop failed: {error}') from error
    sections = build_sampler_sections(
        startups['baseline'], startups['candidate'], pairs, label)
    reports = {side: dict(worktree=str(checkouts[side].resolve()),
                           corpus=sections[side]['corpus'],
                           j2k=sections[side]['j2k'])
               for side in checkouts}
    return reports


def build_sampler_report(checkouts, shas, libraries, corpus, fixture, toolchain,
                         slowdown_candidate_ns, label):
    """Build each helper once, then one bounded collection with both alive."""
    binaries = {side: build_sampler_helper(checkout, toolchain, f'{side} sampler build')
                for side, checkout in checkouts.items()}
    return collect_with_binaries(checkouts, binaries, shas, libraries, corpus,
                                 fixture, toolchain, slowdown_candidate_ns,
                                 label)


def compare(args):
    if args.linux_opt3_faults:
        require(sys.platform == 'linux' and os.environ.get('CARGO_PROFILE_RELEASE_OPT_LEVEL') == '3',
                'HEVC fault probe requires the Linux opt-level 3 diagnostic')
    positive_output = getattr(args, 'positive_output', None)
    aa_positive = getattr(args, 'aa_positive_control', False)
    hevc_phases = getattr(args, 'hevc_phases', False) is True
    harness_revision = getattr(args, 'harness_revision', None)
    # argparse always yields str-or-None; a Mock attribute (legacy test
    # namespaces without the flag) counts as unset rather than a revision.
    if not isinstance(harness_revision, str):
        harness_revision = None
    if harness_revision is not None:
        require(SHA_PATTERN.fullmatch(harness_revision),
                'harness revision must be a full SHA value')
        require(not args.aa_control and not aa_positive and positive_output is None
                and not args.linux_opt3_faults and not hevc_phases,
                'harness revision does not run with A/A, fault-probe, or hevc-phases modes')
    if hevc_phases:
        require(not args.aa_control and not aa_positive and positive_output is None
                and not args.linux_opt3_faults and harness_revision is None,
                'hevc-phases does not run with A/A or fault-probe modes')
    if args.linux_opt3_faults:
        require(not args.aa_control and not aa_positive and positive_output is None
                and not hevc_phases and harness_revision is None,
                'fault probe does not run with A/A controls')
    repo, corpus, output = args.repo.resolve(), args.corpus.resolve(), args.output.resolve()
    if positive_output is not None:
        positive_output = positive_output.resolve()
        require(args.aa_control and not aa_positive,
                'positive output requires --aa-control without --aa-positive-control')
        require(positive_output != output,
                'positive output must differ from the A/A output path')
    global ROUNDS, SAMPLES_PER_SIDE, ROUND_ORDER
    schedule_rounds = getattr(args, 'schedule_rounds', None)
    if schedule_rounds is not None:
        require(args.aa_control and not aa_positive
                and positive_output is None and not hevc_phases
                and harness_revision is None and not args.linux_opt3_faults,
                'schedule variant requires plain --aa-control')
        require(type(schedule_rounds) is int and schedule_rounds >= 4
                and schedule_rounds % 2 == 0,
                'schedule rounds must be an even integer of at least 4')
    same_binary = getattr(args, 'aa_same_binary', False) is True
    if same_binary:
        require(args.aa_control and not aa_positive
                and positive_output is None and not hevc_phases
                and harness_revision is None and not args.linux_opt3_faults,
                'same-binary variant requires plain --aa-control')
        require(args.baseline == args.candidate,
                'same-binary A/A requires identical baseline and candidate revisions')
        require(schedule_rounds is None,
                'same-binary requires the default schedule')
    ROUNDS = 16 if schedule_rounds is None else schedule_rounds
    SAMPLES_PER_SIDE = ROUNDS * BLOCK_SAMPLES
    ROUND_ORDER = _alternating_round_order(ROUNDS)
    require(COMMAND_SECONDS > 0, 'command timeout must be positive')
    require(0 < SAMPLER_IO_SECONDS <= COMMAND_SECONDS,
            'sampler I/O timeout must be positive and no greater than command timeout')
    require(repo.is_dir() and corpus.is_dir(), 'repo and corpus directories are required')
    require(SHA_PATTERN.fullmatch(args.baseline) and SHA_PATTERN.fullmatch(args.candidate),
            'baseline and candidate must be full SHA values')
    require(args.warmups == WARMUPS_PER_BLOCK and args.samples == SAMPLES_PER_SIDE
            and ROUNDS * BLOCK_SAMPLES == SAMPLES_PER_SIDE,
            'iteration budget must be 16 rounds of 15 samples with 2 warmups per block')
    if args.aa_control or aa_positive:
        require(args.baseline == args.candidate,
                'A/A controls require baseline and candidate to be the same revision')
        require(not args.linux_opt3_faults and not hevc_phases
                and harness_revision is None,
                'A/A controls do not run with the fault probe')
    with tempfile.TemporaryDirectory(prefix='iris-parity-source-') as scratch, ExitStack() as stack:
        scratch = Path(scratch)
        baseline = stack.enter_context(worktree(repo, args.baseline, scratch, 'baseline'))
        candidate = stack.enter_context(worktree(repo, args.candidate, scratch, 'candidate'))
        harness_checkout = None
        if harness_revision is not None:
            harness_checkout = stack.enter_context(
                worktree(repo, harness_revision, scratch, 'harness'))
        sources = stage_common_examples(repo, baseline, candidate, harness_checkout)
        toolchain = pinned_toolchain(candidate)
        harness = sources[HARNESS]
        harness_sha = digest(harness)
        build_script_sha = digest(sources[str(BUILD_SCRIPT)])
        require(digest(baseline / 'tests/preview-corpus/fixtures.json')
                == digest(candidate / 'tests/preview-corpus/fixtures.json'),
                'paired revisions pin different corpus manifests')

        if hevc_phases:
            slowdown_ns = hevc_phases_slowdown_ns()
            checkouts = dict(baseline=baseline, candidate=candidate)
            shas = dict(baseline=args.baseline, candidate=args.candidate)
            binaries = {side: build_sampler_helper(checkout, toolchain,
                                                    f'{side} hevc-phases build')
                        for side, checkout in checkouts.items()}
            envs = hevc_phase_envs(
                cargo_env(shas['baseline'], args.warmups, args.samples,
                          toolchain=toolchain),
                cargo_env(shas['candidate'], args.warmups, args.samples,
                          toolchain=toolchain))
            phases = {}
            for side in ('baseline', 'candidate'):
                text, _ = run([str(binaries[side]), str(corpus), 'hevc-phases'],
                              checkouts[side], envs[side], f'{side} hevc-phases')
                phases[side] = parse_hevc_phases(text, f'{side} hevc-phases')
            report = build_hevc_phases_report(args.baseline, args.candidate,
                                              phases['baseline'], phases['candidate'],
                                              library_slowdown_ns=slowdown_ns)
            report['cargo_profile_release_opt_level'] = os.environ.get(
                'CARGO_PROFILE_RELEASE_OPT_LEVEL')
            output.parent.mkdir(parents=True, exist_ok=True)
            output.write_text(report_bytes(report), encoding='utf-8')
            return output

        fixture = scratch / FIXTURE
        run(cargo_example_command(GENERATOR, fixture), candidate,
            cargo_env(args.candidate, args.warmups, args.samples, toolchain=toolchain),
            'J2K fixture generation')
        require(digest(fixture) == FIXTURE_SHA256 and fixture.stat().st_size == FIXTURE_SIZE,
                'generated J2K fixture does not match its pin')

        checkouts = dict(baseline=baseline, candidate=candidate)
        shas = dict(baseline=args.baseline, candidate=args.candidate)
        libraries = {
            name: (stage_pdfium_library(args.pdfium_library, checkout, f'{name} PDFium staging')
                   if args.pdfium_library is not None else None)
            for name, checkout in checkouts.items()
        }
        def assemble(reports, diagnostic=None):
            paired_corpus, paired_j2k, unpaired = pairing_plan(
                reports['baseline'], reports['candidate'])
            body = dict(
                schema='iris.parity_source_compare.v1', parity_claim=PARITY_CLAIM,
                source_revision=dict(baseline=args.baseline, candidate=args.candidate),
                cargo_lock_sha256=dict(baseline=digest(baseline / 'Cargo.lock'),
                                       candidate=digest(candidate / 'Cargo.lock')),
                harness_sha256=harness_sha,
                corpus_harness_sha256=digest(sources[CORPUS_HARNESS]),
                build_script_sha256=build_script_sha,
                fixture_pin=dict(filename=FIXTURE, sha256=FIXTURE_SHA256,
                                 size_bytes=FIXTURE_SIZE),
                baseline=reports['baseline'], candidate=reports['candidate'],
                paired_latency=paired_corpus, paired_j2k=paired_j2k,
                unpaired=unpaired,
                measurement_rounds=measurement_rounds(),
                cargo_net_offline=os.environ.get('CARGO_NET_OFFLINE'),
                limits=(
                    'Linux opt-level 3 HEVC fault probe: sequential per-process diagnostic; '
                    'no parity or release-gate evidence.'
                    if args.linux_opt3_faults else
                    'Same-runner same-operation paired sampler: helpers built once '
                    'and kept alive, SAME operation interleaved B/C then C/B across '
                    f'{ROUNDS} rounds x {BLOCK_SAMPLES} matched pairs ({SAMPLES_PER_SIDE} samples/side/operation, '
                    f'2 warmups, {ROUNDS} block medians); '
                    'no UI latency, platform or feature-parity claim.'),
            )
            body = mark_harness_override(body, harness_revision)
            if diagnostic == 'aa':
                body = mark_aa_control(body, True)
            elif diagnostic == 'positive':
                body = mark_positive_control(body, True)
                outcomes = positive_detection_outcomes(body)
                body['positive_detection'] = dict(
                    detected=all(outcome.get('detected') is True
                                 for outcome in outcomes),
                    operations=outcomes)
            return body

        if args.linux_opt3_faults:
            rounds = [
                measure_round(number, order, checkouts, shas, libraries, corpus,
                              fixture, args.warmups, BLOCK_SAMPLES, toolchain,
                              True)
                for number, order in enumerate(ROUND_ORDER, 1)
            ]
            reports = {
                name: dict(
                    worktree=str(checkout.resolve()),
                    corpus=pool_round_sections(rounds, name, 'corpus',
                                               PREVIEW_OPERATIONS,
                                               f'{name} corpus'),
                    j2k=pool_round_sections(rounds, name, 'j2k', {J2K_OPERATION},
                                            f'{name} J2K'),
                )
                for name, checkout in checkouts.items()
            }
            report = assemble(reports)
            for name in HEVC_CONTROLS:
                control = {side: pool_round_sections(rounds, side, name,
                                                     {HEVC_OPERATION},
                                                     f'{side} {name}')
                           for side in reports}
                control['paired_latency'] = paired_records(
                    control['baseline'], control['candidate'], name)
                report[name] = control
            output.parent.mkdir(parents=True, exist_ok=True)
            output.write_text(report_bytes(report), encoding='utf-8')
            return output

        if aa_positive:
            reports = build_sampler_report(
                checkouts, shas, libraries, corpus, fixture, toolchain,
                POSITIVE_SLOWDOWN_NS, 'positive sampler')
            report = assemble(reports, diagnostic='positive')
            output.parent.mkdir(parents=True, exist_ok=True)
            output.write_text(report_bytes(report), encoding='utf-8')
            require_positive_detection(report)
            return output

        if positive_output is not None:
            binaries = {side: build_sampler_helper(checkout, toolchain,
                                                   f'{side} sampler build')
                        for side, checkout in checkouts.items()}
            reports = collect_with_binaries(
                checkouts, binaries, shas, libraries, corpus, fixture,
                toolchain, 0, 'paired sampler')
            report = assemble(reports, diagnostic='aa')
            output.parent.mkdir(parents=True, exist_ok=True)
            output.write_text(report_bytes(report), encoding='utf-8')
            positive_reports = collect_with_binaries(
                checkouts, binaries, shas, libraries, corpus, fixture,
                toolchain, POSITIVE_SLOWDOWN_NS, 'positive sampler')
            positive_report = assemble(positive_reports, diagnostic='positive')
            positive_output.parent.mkdir(parents=True, exist_ok=True)
            positive_output.write_text(report_bytes(positive_report),
                                       encoding='utf-8')
            require_positive_detection(positive_report)
            return output
        try:
            same_binary_sha = None
            if same_binary:
                helper = build_sampler_helper(
                    checkouts['candidate'], toolchain, 'candidate sampler build')
                binaries = dict(baseline=helper, candidate=helper)
                reports = collect_with_binaries(
                    checkouts, binaries, shas, libraries, corpus, fixture,
                    toolchain, 0, 'paired sampler')
                same_binary_sha = hashlib.sha256(
                    Path(helper).read_bytes()).hexdigest()
            else:
                reports = build_sampler_report(
                    checkouts, shas, libraries, corpus, fixture, toolchain, 0,
                    'paired sampler')
            report = assemble(
                reports, diagnostic='aa' if args.aa_control else None)
            if same_binary:
                report['same_binary_helper_sha256'] = same_binary_sha
            output.parent.mkdir(parents=True, exist_ok=True)
            output.write_text(report_bytes(report), encoding='utf-8')
        finally:
            ROUNDS = 16
            SAMPLES_PER_SIDE = ROUNDS * BLOCK_SAMPLES
            ROUND_ORDER = _alternating_round_order(ROUNDS)
        return output


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--linux-opt3-faults', action='store_true')
    parser.add_argument('--hevc-phases', action='store_true',
                        help='report-only HEVC phase-attribution diagnostic; '
                             'sequential per-side loops, never gate evidence')
    parser.add_argument('--aa-control', action='store_true',
                        help='same-build noise-floor control: requires --baseline == --candidate; '
                             'labels the report diagnostic so it can never satisfy the release gate')
    parser.add_argument('--aa-same-binary', action='store_true',
                        help='diagnostic A/A only: build the candidate helper once and launch '
                             'that same binary for both sampler sides; records '
                             'same_binary_helper_sha256; requires plain --aa-control with '
                             'the default schedule; never gate evidence')
    parser.add_argument('--aa-positive-control', action='store_true',
                        help='same-build positive control: candidate injects a deterministic '
                             'slowdown inside the measured interval; diagnostic-only, never gate evidence')
    parser.add_argument('--schedule-rounds', type=int, default=None,
                        help='diagnostic A/A only: genuinely collect this many '
                             'even rounds (at least 4) instead of 16; requires '
                             '--samples rounds*15; never gate evidence')
    parser.add_argument('--positive-output', type=Path, default=None,
                        help='with --aa-control, also write the positive-control report in one invocation')
    parser.add_argument('--harness-revision', default=None,
                        help='stage examples+build script from this revision on both sides; '
                             'report-only harness A/B diagnostic, never gate evidence')
    parser.add_argument('--repo', type=Path, default=ROOT)
    parser.add_argument('--baseline', default=BASELINE_SHA)
    parser.add_argument('--candidate', required=True)
    parser.add_argument('--corpus', type=Path, required=True)
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--warmups', type=int, default=WARMUPS_PER_BLOCK,
                        help='warmups per block; fixed at 2 by the paired budget')
    parser.add_argument('--samples', type=int, default=SAMPLES_PER_SIDE,
                        help='total samples per side; fixed at 240 by the paired budget')
    parser.add_argument('--pdfium-library', type=Path, default=None,
                        help='verified PDFium library staged into both worktrees')
    args = parser.parse_args()
    try:
        print(f'wrote {compare(args)} (report-only; release hold unchanged)')
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError,
            json.JSONDecodeError) as error:
        parser.exit(1, f'parity source compare failed: {error}\n')


if __name__ == '__main__':
    main()
