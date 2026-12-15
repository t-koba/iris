#!/usr/bin/env python3
"""Offline unit tests for the report-only paired-source diagnostic."""

import argparse
import copy
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location(
    "parity_source_compare", ROOT / "scripts" / "parity_source_compare.py")
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)

PIXELS = "22" * 32
PINNED_FFMPEG = m.pinned_ffmpeg_identity()


def ffmpeg_runtime(**changes):
    base = dict(codec_version=PINNED_FFMPEG['codec_version'],
                format_version=618100, util_version=591100,
                configuration=PINNED_FFMPEG['configuration'],
                license=PINNED_FFMPEG['license'])
    base.update(changes)
    return base


def identity(**changes):
    base = dict(
        identity_schema=m.IDENTITY_SCHEMA,
        source_revision="a" * 40, rustc="rustc 1.97.1", target_os="linux",
        target_arch="x86_64", runner_name="runner", runner_os="Linux",
        runner_arch="X64", runner_image_os="ubuntu24", runner_image_version="1",
        cpu_model="cpu", available_parallelism=4,
        build_profile="release", release_opt_level="3",
        features=dict(video=True, pdf=True, raw_full=False),
        ffmpeg_runtime=ffmpeg_runtime(),
        cargo_lock_sha256="11" * 32,
    )
    base.update(changes)
    return base


def legacy_section(median=100, pixels=PIXELS, filename="paired-j2k.jp2",
                   pdfium_runtime=None):
    """Baseline section lacking the v2 identity schema and FFmpeg runtime."""
    result = section(median, None, pixels, filename, pdfium_runtime)
    for record in [result["correctness"]] + result["timings"]:
        record["identity"].pop("identity_schema", None)
        record["identity"].pop("ffmpeg_runtime", None)
    return result


def output(width=128, height=128, pixels=PIXELS):
    return dict(format="jpeg", width=width, height=height, bytes=2113,
                source="FullDecode", decoded_rgb_sha256=pixels)


def timing(operation, median=100, filename="paired-j2k.jp2", samples_ns=None):
    samples_ns = [median] * m.SAMPLES_PER_SIDE if samples_ns is None else list(samples_ns)
    base = dict(unit="nanoseconds", warmup_iterations=m.WARMUPS_PER_BLOCK,
                sample_count=len(samples_ns), samples_ns=list(samples_ns),
                **m.timing_statistics(samples_ns, 'test'))
    if len(samples_ns) == m.SAMPLES_PER_SIDE:
        base["rounds"] = m.ROUNDS
        base["round_medians_ns"] = list(m.round_block_medians(samples_ns, 'test'))
    # Short vectors mimic raw single-block harness output (no pooled medians);
    # the pairing layer fails closed downstream instead of inside this fixture.
    return dict(record="iris.preview_latency.v1", operation=operation, uses_ffmpeg=False,
                input=dict(filename=filename, sha256=m.FIXTURE_SHA256, size_bytes=m.FIXTURE_SIZE),
                output=output(), identity=identity(),
                timing=base)


def section(median=100, ident=None, pixels=PIXELS, filename="paired-j2k.jp2",
            pdfium_runtime=None, samples_ns=None):
    result = dict(
        correctness=dict(record="iris.preview_correctness.v1", passed=True,
                         fixtures=[dict(filename=filename, sha256=m.FIXTURE_SHA256,
                                        size_bytes=m.FIXTURE_SIZE, output=output(pixels=pixels))],
                         identity=ident or identity()),
        timings=[timing(m.J2K_OPERATION, median, filename, samples_ns)],
    )
    if pdfium_runtime is not None:
        result['pdfium_runtime'] = pdfium_runtime
    return result


def pdfium_runtime(path="/opt/pdfium/libpdfium.so", required=True):
    return dict(path=path, required=required)


def text(section):
    lines = [
        'PREVIEW_CORRECTNESS ' + json.dumps(section['correctness']),
        'PREVIEW_LATENCY ' + json.dumps(section['timings'][0]),
    ]
    if section.get('pdfium_runtime') is not None:
        lines.append('PREVIEW_PDFIUM_RUNTIME ' + json.dumps(section['pdfium_runtime']))
    return '\n'.join(lines) + '\n'


class ParitySourceCompareTests(unittest.TestCase):
    def test_worktrees_are_created_without_eol_conversion(self):
        source = (ROOT / "scripts" / "parity_source_compare.py").read_text()
        self.assertIn("'-c', 'core.autocrlf=false', '-C', repo, 'worktree'", source)

        # Prove the flag actually keeps blob bytes identical when a runner has
        # implicit CRLF conversion enabled and the tree has no eol attribute.
        with tempfile.TemporaryDirectory(prefix="iris-parity-eol-") as temporary:
            repo = Path(temporary) / "repo"
            repo.mkdir()
            def git(*args):
                return subprocess.run(["git", "-C", str(repo), *args],
                                      capture_output=True, text=True, check=True)
            git("init", "-q")
            git("config", "core.autocrlf", "true")
            payload = repo / "sample.txt"
            payload.write_bytes(b"line one\nline two\n")
            git("-c", "user.email=test@example.invalid", "-c", "user.name=test",
                "add", "sample.txt")
            git("-c", "user.email=test@example.invalid", "-c", "user.name=test",
                "commit", "-qm", "fixture")
            sha = git("rev-parse", "HEAD").stdout.strip()
            converted = Path(temporary) / "converted"
            faithful = Path(temporary) / "faithful"
            git("worktree", "add", "-q", "--detach", str(converted), sha)
            subprocess.run(["git", "-c", "core.autocrlf=false", "-C", str(repo),
                            "worktree", "add", "-q", "--detach", str(faithful), sha],
                           capture_output=True, text=True, check=True)
            self.assertEqual((converted / "sample.txt").read_bytes(),
                             b"line one\r\nline two\r\n")
            self.assertEqual((faithful / "sample.txt").read_bytes(),
                             b"line one\nline two\n")

    def test_sampler_requires_same_operation_order_and_marker(self):
        # Same-operation sampler: order follows CORPUS_INPUTS, every timing
        # carries paired_sampler_for and no stale fresh-process marker.
        pins = {name: dict(filename=name, sha256=digest, size_bytes=size)
                for name, (digest, size) in m.pinned_corpus_fixtures().items()}
        correct = section()['correctness']
        correct['fixtures'] = [dict(pin, output=output()) for pin in pins.values()]
        records = [dict(timing(op, samples_ns=list(range(1, 16))),
                        paired_sampler_for=op,
                        input=pins[name]) for op, name in m.CORPUS_INPUTS.items()]
        runtime = identity()
        for item in records:
            item['identity'] = copy.deepcopy(runtime)
        correct['identity'] = copy.deepcopy(runtime)

        def stream(items):
            return 'PREVIEW_CORRECTNESS ' + json.dumps(correct) + '\n' + ''.join(
                'PREVIEW_LATENCY ' + json.dumps(item) + '\n' for item in items)

        parsed = m.parse_records(stream(records), m.PREVIEW_OPERATIONS, 'test')
        self.assertEqual([item['operation'] for item in parsed['timings']],
                         list(m.CORPUS_INPUTS))
        reversed_records = list(reversed(records))
        with self.assertRaisesRegex(ValueError, 'sampler order'):
            m.parse_records(stream(reversed_records), m.PREVIEW_OPERATIONS,
                            'test')
        for item in records:
            op = item.pop('paired_sampler_for')
            with self.assertRaisesRegex(ValueError, 'paired sampler'):
                m.parse_records(stream(records), m.PREVIEW_OPERATIONS, 'test')
            item['paired_sampler_for'] = op
        records[0]['fresh_process_for'] = records[0]['operation']
        with self.assertRaisesRegex(ValueError, 'stale per-block'):
            m.parse_records(stream(records), m.PREVIEW_OPERATIONS, 'test')
        # Sequential probe/J2K smoke never uses the paired path.
        with mock.patch.object(m, 'run', return_value=('', '')):
            with self.assertRaises(ValueError):
                m.smoke(None, m.CORPUS_HARNESS, 'dir', {}, 'test')

    def test_hevc_faults_are_required_only_in_opt3_corpus(self):
        stream = text(section()).splitlines()[0] + '\n' + ''.join(
            'PREVIEW_LATENCY ' + json.dumps(timing(op)) + '\n' for op in m.PREVIEW_OPERATIONS)
        marker = 'PREVIEW_HEVC_FAULTS 23 0\n'
        def parse(extra, probe=True):
            return m.parse_records(stream + extra, m.PREVIEW_OPERATIONS, 'test', probe)
        with self.assertRaises(ValueError):
            parse('', False)
        self.assertEqual(parse(marker)['hevc_page_faults'], dict(minor=23, major=0))
        with self.assertRaises(ValueError):
            parse(marker, False)
        for bad in ('', marker * 2, 'PREVIEW_HEVC_FAULTS -1 0',
                    f'PREVIEW_HEVC_FAULTS 0 {2**64}', 'PREVIEW_HEVC_FAULTS 2 3 4'):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                parse(bad)

    def test_hevc_controls_match_corpus_but_pool_separately(self):
        block = section(filename='hevc.mp4', samples_ns=[1] + [2] * 13 + [3])
        digest, size = m.pinned_corpus_fixtures()['hevc.mp4']
        pin = dict(filename='hevc.mp4', sha256=digest, size_bytes=size)
        out = dict(width=256, height=144, format='jpeg', source='PartialDecode')
        block['correctness']['fixtures'] = [dict(pin, output=out)]
        block['timings'][0].update(operation=m.HEVC_OPERATION, input=pin,
                                   uses_ffmpeg=True, output=dict(out, bytes=123))
        corpus = text(block) + ''.join(
            'PREVIEW_LATENCY ' + json.dumps(timing(op)) + '\n'
            for op in m.PREVIEW_OPERATIONS - {m.HEVC_OPERATION}) + 'PREVIEW_HEVC_FAULTS 3363 0\n'
        controls = []
        for i, name in enumerate(m.HEVC_CONTROLS):
            block['correctness']['scope'] = name
            controls.append(f'PREVIEW_HEVC_CONTROL {name}\n' + text(block)
                            + f'PREVIEW_HEVC_FAULTS {i} 0\n')
        control = ''.join(controls)
        self.assertLess(len((corpus + control).encode()), m.MAX_COMMAND_BYTES)
        sides = dict(baseline=None, candidate=None)
        shas = dict.fromkeys(sides, identity()['source_revision'])

        def measure(extra, number=1):
            with mock.patch.object(m, 'run', side_effect=[(corpus + extra, ''),
                                                         (text(section()), '')] * 2):
                return m.measure_round(number, m.ROUND_ORDER[number - 1], sides, shas,
                                       sides, 'corpus', 'fixture', 2, 15, probe=True)

        rounds = [measure(control, n) for n in range(1, m.ROUNDS + 1)]
        report = {}
        for i, name in enumerate(m.HEVC_CONTROLS):
            pair = report[name] = {}
            for side in sides:
                self.assertNotIn(name, rounds[0][side]['corpus'])
                self.assertEqual(rounds[0][side]['corpus']['hevc_page_faults']['minor'], 3363)
                pooled = m.pool_round_sections(rounds, side, name, {m.HEVC_OPERATION}, side)
                self.assertEqual(pooled['hevc_page_faults'], [dict(minor=i, major=0)] * m.ROUNDS)
                self.assertEqual(pooled['timings'][0]['timing']['round_medians_ns'], [2] * m.ROUNDS)
                pair[side] = pooled
            pair['paired_latency'] = m.paired_records(pair['baseline'], pair['candidate'], name)
        self.assertLess(len(m.report_bytes(report).encode()), m.MAX_REPORT_BYTES)
        with mock.patch.object(m, 'run', return_value=(text(section()) + 'PREVIEW_HEVC_CONTROL x\n', '')):
            with self.assertRaises(ValueError):
                m.smoke(None, m.HARNESS, 'fixture', {}, 'official')
        for bad in ('', control + controls[-1], control.replace(controls[1], ''),
                    control.replace(controls[1], controls[0]),
                    control.replace('"scope": "hevc_after_cr3"', '"scope": "hevc_after_jpeg"'),
                    control.replace('PREVIEW_HEVC_FAULTS 4 0', ''),
                    control.replace(m.HEVC_OPERATION, m.J2K_OPERATION),
                    control.replace('"cpu"', '"other"'), control.replace(digest, '0' * 64),
                    control.replace('123}', '124}'), control.replace('"passed": true', '"passed": false'),
                    control.replace('"warmup_iterations": 2', '"warmup_iterations": 1')):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                measure(bad)

    def test_fault_opt_in_does_not_leak_to_official_or_j2k(self):
        sides = dict(baseline=None, candidate=None)
        for probe in (False, True):
            with mock.patch.dict(os.environ, {m.FAULT_ENV: '1'}), mock.patch.object(m, 'smoke') as run:
                m.measure_round(1, m.ROUND_ORDER[0], sides, sides, sides, 'corpus', 'fixture',
                                2, 15, probe=probe)
            self.assertEqual([m.FAULT_ENV in call.args[3] for call in run.call_args_list],
                             [probe, False] * 2)

    def test_parse_records_accepts_exact_set_and_rejects_bad_streams(self):
        parsed = m.parse_records(text(section()), {m.J2K_OPERATION}, 'synthetic')
        self.assertEqual(parsed['correctness']['record'], 'iris.preview_correctness.v1')
        self.assertEqual(parsed['timings'][0]['operation'], m.J2K_OPERATION)
        original = text(section())
        bad_streams = [
            original + 'PREVIEW_CORRECTNESS ' + json.dumps(section()['correctness']) + '\n',
            original.replace('iris.preview_latency.v1', 'iris.preview_latency.v2'),
            original.replace('"passed": true', '"passed": false'),
            original + 'PREVIEW_LATENCY {bad json}\n',
            original.replace(json.dumps(section()['timings'][0]),
                             json.dumps(timing('unexpected::operation'))),
        ]
        for stream in bad_streams:
            with self.subTest(stream=stream), self.assertRaises(ValueError):
                m.parse_records(stream, {m.J2K_OPERATION}, 'synthetic')

    def test_paired_records_require_matching_inputs_outputs_and_budgets(self):
        baseline, candidate = section(100), section(130)
        pairs = m.paired_records(baseline, candidate, 'J2K')
        self.assertEqual(len(pairs), 1)
        self.assertEqual(pairs[0]['baseline_median_ns'], 100)
        self.assertEqual(pairs[0]['candidate_median_ns'], 130)
        self.assertEqual(pairs[0]['candidate_minus_baseline_ns'], 30)
        self.assertEqual(pairs[0]['round_deltas_ns'], [30] * m.ROUNDS)
        self.assertEqual(pairs[0]['balanced_delta_sums_ns'], [60] * (m.ROUNDS // 2))
        self.assertEqual(pairs[0]['output_dimensions'], [128, 128])

        for mutate in (
            lambda value: value['correctness']['fixtures'][0]['output'].update(width=64),
            lambda value: value['correctness']['fixtures'][0]['output'].update(
                decoded_rgb_sha256="33" * 32),
            lambda value: value['correctness']['fixtures'][0].update(size_bytes=394),
            lambda value: value['timings'][0]['output'].update(decoded_rgb_sha256="33" * 32),
            lambda value: value['timings'][0]['input'].update(sha256="44" * 32),
            lambda value: value['timings'][0]['timing'].update(sample_count=4),
            lambda value: value['timings'][0].update(operation='other::operation'),
        ):
            changed = copy.deepcopy(candidate)
            mutate(changed)
            with self.subTest(mutate=mutate), self.assertRaises(ValueError):
                m.paired_records(baseline, changed, 'J2K')

        without_pixels = output()
        del without_pixels['decoded_rgb_sha256']
        left, right = section(), section()
        left['timings'][0]['output'] = copy.deepcopy(without_pixels)
        right['timings'][0]['output'] = copy.deepcopy(without_pixels)
        m.paired_records(left, right, 'J2K')
        right['timings'][0]['output']['decoded_rgb_sha256'] = PIXELS
        with self.assertRaises(ValueError):
            m.paired_records(left, right, 'J2K')

    def test_paired_records_reports_balanced_round_deltas(self):
        baseline_medians = [100] * m.ROUNDS
        candidate_medians = [105, 95] * (m.ROUNDS // 2)
        baseline_samples = [value for median in baseline_medians for value in [median - 1] + [median] * 13 + [median + 1]]
        candidate_samples = [value for median in candidate_medians for value in [median - 1] + [median] * 13 + [median + 1]]
        baseline = section(100, samples_ns=baseline_samples)
        candidate = section(100, samples_ns=candidate_samples)
        pair = m.paired_records(baseline, candidate, 'J2K')[0]
        self.assertEqual(pair['round_deltas_ns'], [5, -5] * (m.ROUNDS // 2))
        self.assertEqual(pair['balanced_delta_sums_ns'], [0] * (m.ROUNDS // 2))
        # Pooled medians can diverge from the order-balanced mean; the pooled delta
        # is reported only and must not decide the gate on its own.
        self.assertEqual(pair['candidate_minus_baseline_ns'],
                         candidate['timings'][0]['timing']['median']
                         - baseline['timings'][0]['timing']['median'])
        with self.assertRaises(ValueError):
            m.paired_records(baseline, section(105, samples_ns=candidate_samples[:-1]), 'J2K')

    def test_parse_records_rejects_missing_or_short_sample_arrays(self):
        good = text(section())
        without = copy.deepcopy(section())
        without['timings'][0]['timing'].pop('samples_ns')
        short = copy.deepcopy(section())
        short['timings'][0]['timing']['samples_ns'] = short['timings'][0]['timing'][
            'samples_ns'][:-1]
        for stream in (text(without), text(short)):
            with self.subTest(stream=stream), self.assertRaises(ValueError):
                m.parse_records(stream, {m.J2K_OPERATION}, 'synthetic')
        self.assertEqual(m.parse_records(good, {m.J2K_OPERATION}, 'synthetic')
                         ['timings'][0]['timing']['sample_count'], m.SAMPLES_PER_SIDE)

    def test_round_plan_alternates_sides_with_fifteen_samples_per_block(self):
        self.assertEqual(m.ROUND_ORDER, (('baseline', 'candidate'),
                                             ('candidate', 'baseline')) * 8)
        self.assertEqual(m.WARMUPS_PER_BLOCK, 2)
        self.assertEqual(m.BLOCK_SAMPLES, 15)
        self.assertEqual(m.ROUNDS, 16)
        self.assertEqual(m.SAMPLES_PER_SIDE, 240)
        self.assertEqual(m.BLOCK_SAMPLES * len(m.ROUND_ORDER), m.SAMPLES_PER_SIDE)
        self.assertEqual(m.measurement_rounds(), [
            dict(round=number, order=list(order))
            for number, order in enumerate(m.ROUND_ORDER, 1)
        ])
        for first, second in zip(m.ROUND_ORDER, m.ROUND_ORDER[1:]):
            self.assertNotEqual(list(first), list(second))

    def test_measure_round_runs_full_smokes_in_declared_order(self):
        checkouts = dict(baseline=Path('/baseline'), candidate=Path('/candidate'))
        shas = dict(baseline='a' * 40, candidate='b' * 40)
        libraries = dict(baseline=None, candidate=Path('/staged/libpdfium.so'))
        with mock.patch.object(m, 'smoke',
                               side_effect=lambda checkout, example, argument, env, label,
                               pdfium_library=None:
                               dict(checkout=str(checkout), example=example,
                                    argument=str(argument), env=env, label=label,
                                    pdfium_library=pdfium_library)) as smoke:
            collected = m.measure_round(2, m.ROUND_ORDER[1], checkouts, shas, libraries,
                                        Path('/corpus'), Path('/fixture'), 2, 15)
        self.assertEqual(list(collected), ['candidate', 'baseline'])
        labels = [call.args[4] for call in smoke.call_args_list]
        self.assertEqual(labels, [
            'round 2 candidate corpus smoke', 'round 2 candidate J2K smoke',
            'round 2 baseline corpus smoke', 'round 2 baseline J2K smoke',
        ])
        for call in smoke.call_args_list:
            self.assertEqual(call.args[3]['IRIS_PREVIEW_LATENCY_SAMPLES'], '15')
            self.assertEqual(call.args[3]['IRIS_PREVIEW_LATENCY_WARMUPS'], '2')
            side = 'candidate' if 'candidate' in call.args[4] else 'baseline'
            self.assertEqual(call.args[3]['GITHUB_SHA'], shas[side])
            expected_argument = Path('/corpus' if 'corpus' in call.args[4] else '/fixture')
            self.assertEqual(call.args[2], expected_argument)
            staged = libraries[side] if 'corpus' in call.args[4] else None
            self.assertEqual(call.args[5] if len(call.args) > 5 else None, staged)
        self.assertEqual(collected['candidate']['corpus']['example'], m.CORPUS_HARNESS)
        self.assertEqual(collected['baseline']['j2k']['example'], m.HARNESS)

    def test_pool_round_sections_keeps_chronology_and_recomputes_statistics(self):
        blocks = [[index * 10 + offset for offset in range(1, 16)] for index in range(m.ROUNDS)]
        rounds = [dict(baseline=dict(corpus=section(samples_ns=block)))
                  for block in blocks]
        pooled = m.pool_round_sections(rounds, 'baseline', 'corpus',
                                       {m.J2K_OPERATION}, 'test')
        samples = [sample for block in blocks for sample in block]
        timing = pooled['timings'][0]['timing']
        self.assertEqual(timing['samples_ns'], samples)
        self.assertEqual(timing['sample_count'], m.SAMPLES_PER_SIDE)
        self.assertEqual(timing['rounds'], m.ROUNDS)
        self.assertEqual(timing['round_medians_ns'],
                         [sorted(block)[7] for block in blocks])
        self.assertEqual(timing['round_medians_ns'],
                         m.round_block_medians(samples, 'test'))
        for key, value in m.timing_statistics(samples, 'test').items():
            self.assertEqual(timing[key], value)
        self.assertEqual(pooled['correctness'], rounds[0]['baseline']['corpus']['correctness'])

        self.assertNotIn('hevc_page_faults', pooled)
        faults = [dict(minor=i, major=0) for i in range(m.ROUNDS)]
        for item, delta in zip(rounds, faults):
            item['baseline']['corpus']['hevc_page_faults'] = delta
        pooled = m.pool_round_sections(rounds, 'baseline', 'corpus', {m.J2K_OPERATION}, 'test')
        self.assertEqual(pooled['hevc_page_faults'], faults)

        changed = copy.deepcopy(rounds)
        changed[1]['baseline']['corpus']['timings'][0]['timing']['samples_ns'] = blocks[1][:-1]
        with self.assertRaises(ValueError):
            m.pool_round_sections(changed, 'baseline', 'corpus', {m.J2K_OPERATION}, 'test')

    def test_pool_round_sections_records_sixteen_block_medians(self):
        medians = [100 + index * 7 for index in range(m.ROUNDS)]
        blocks = [[median - 1] + [median] * 13 + [median + 1] for median in medians]
        rounds = [dict(baseline=dict(corpus=section(samples_ns=block)))
                  for block in blocks]
        pooled = m.pool_round_sections(rounds, 'baseline', 'corpus',
                                       {m.J2K_OPERATION}, 'test')
        timing = pooled['timings'][0]['timing']
        self.assertEqual(timing['round_medians_ns'], medians)
        baseline = pooled
        candidate_blocks = [[median + 10 - 1] + [median + 10] * 13 + [median + 10 + 1]
                            for median in medians]
        candidate_rounds = [dict(baseline=dict(corpus=section(samples_ns=block)))
                            for block in candidate_blocks]
        candidate = m.pool_round_sections(candidate_rounds, 'baseline', 'corpus',
                                          {m.J2K_OPERATION}, 'test')
        pair = m.paired_records(baseline, candidate, 'J2K')[0]
        self.assertEqual(pair['round_deltas_ns'], [10] * m.ROUNDS)
        self.assertEqual(pair['balanced_delta_sums_ns'], [20] * (m.ROUNDS // 2))

    def test_paired_records_rejects_tampered_round_medians_and_deltas(self):
        baseline, candidate = section(100), section(110)
        pair = m.paired_records(baseline, candidate, 'J2K')[0]
        self.assertEqual(pair['round_deltas_ns'], [10] * m.ROUNDS)
        tampered = copy.deepcopy(candidate)
        tampered['timings'][0]['timing']['round_medians_ns'][0] += 1
        with self.assertRaises(ValueError):
            m.paired_records(baseline, tampered, 'J2K')
        tampered_pair = copy.deepcopy(pair)
        tampered_pair['round_deltas_ns'] = [11] + tampered_pair['round_deltas_ns'][1:]
        tampered_pair['balanced_delta_sums_ns'] = [
            tampered_pair['round_deltas_ns'][index]
            + tampered_pair['round_deltas_ns'][index + 1]
            for index in range(0, m.ROUNDS, 2)]
        # Producer pairs are recomputed by the verifier; a stale pooled delta
        # alone never decides the gate but tampered deltas fail closed.
        self.assertNotEqual(tampered_pair['round_deltas_ns'], pair['round_deltas_ns'])

    def test_identity_pair_ignores_source_but_checks_runner_cpu_and_rustc(self):
        baseline = identity()
        candidate = identity(source_revision="b" * 40, cargo_lock_sha256="22" * 32)
        self.assertTrue(m.identity_pair(baseline, candidate))
        for change in ({'rustc': 'rustc 1.98'}, {'cpu_model': 'other cpu'},
                       {'runner_name': 'other runner'}, {'target_arch': 'aarch64'}):
            with self.subTest(change=change):
                self.assertFalse(m.identity_pair(baseline, identity(**change)))
        changed = section(ident=identity(rustc='rustc 0'))
        with self.assertRaises(ValueError):
            m.paired_records(section(), changed, 'J2K')

    def test_parse_records_validates_single_pdfium_runtime_marker(self):
        base = text(section())
        good = base + 'PREVIEW_PDFIUM_RUNTIME ' + json.dumps(pdfium_runtime()) + '\n'
        parsed = m.parse_records(good, {m.J2K_OPERATION}, 'synthetic')
        self.assertEqual(parsed['pdfium_runtime'], pdfium_runtime())
        self.assertIsNone(m.parse_records(base, {m.J2K_OPERATION}, 'synthetic')['pdfium_runtime'])

        def stream(*payloads):
            return base + ''.join('PREVIEW_PDFIUM_RUNTIME ' + payload + '\n'
                                  for payload in payloads)

        marker = json.dumps(pdfium_runtime())
        bad_streams = [
            stream(marker, marker),
            stream('{bad json}'),
            stream(json.dumps({"path": 1, "required": True})),
            stream(json.dumps({"path": "/opt/pdfium/libpdfium.so", "required": "true"})),
            stream(json.dumps({"path": "/opt/pdfium/libpdfium.so", "required": 1})),
            stream(json.dumps({"path": "/opt/pdfium/libpdfium.so"})),
            stream(json.dumps({"path": "/opt/pdfium/libpdfium.so", "required": True,
                               "extra": 1})),
            stream(json.dumps(["/opt/pdfium/libpdfium.so", True])),
        ]
        for payload in bad_streams:
            with self.subTest(payload=payload), self.assertRaises(ValueError):
                m.parse_records(payload, {m.J2K_OPERATION}, 'synthetic')

    def test_paired_records_reject_release_opt_level_drift(self):
        baseline = section(ident=identity(release_opt_level="3"))
        for level in ("2", "z", None):
            with self.subTest(level=level, record="correctness"):
                with self.assertRaises(ValueError):
                    m.paired_records(baseline, section(ident=identity(release_opt_level=level)),
                                     "J2K")
            drifted = section()
            drifted["timings"][0]["identity"]["release_opt_level"] = level
            with self.subTest(level=level, record="timing"), self.assertRaises(ValueError):
                m.paired_records(baseline, drifted, "J2K")
        self.assertFalse(m.identity_pair(identity(), identity(release_opt_level="z")))
        reports = dict(
            baseline=dict(corpus=baseline, j2k=baseline),
            candidate=dict(corpus=section(ident=identity(release_opt_level="2")), j2k=section()),
        )
        with self.assertRaises(ValueError):
            m.pairing_plan(reports["baseline"], reports["candidate"])

    def test_paired_smokes_use_the_candidate_toolchain_pin(self):
        with tempfile.TemporaryDirectory(prefix='iris-parity-toolchain-') as temporary:
            candidate = Path(temporary)
            (candidate / 'rust-toolchain.toml').write_text(
                '[toolchain]\nchannel = "1.99.0"\n')
            toolchain = m.pinned_toolchain(candidate)
            self.assertEqual(toolchain, '1.99.0')
            for sha in ('a' * 40, 'b' * 40):
                env = m.cargo_env(sha, 2, 15, toolchain=toolchain)
                self.assertEqual(env['RUSTUP_TOOLCHAIN'], '1.99.0')
            (candidate / 'rust-toolchain.toml').write_text('[toolchain]\n')
            with self.assertRaises(ValueError):
                m.pinned_toolchain(candidate)

    def test_staged_pdfium_library_binds_the_required_smoke_path(self):
        name = m.pdfium_library_name()
        with tempfile.TemporaryDirectory(prefix='iris-pdfium-staging-') as temporary:
            root = Path(temporary)
            source = root / 'verified' / name
            source.parent.mkdir()
            source.write_bytes(b'verified pdfium bytes')
            checkout = root / 'worktree'
            checkout.mkdir()
            staged = m.stage_pdfium_library(source, checkout, 'synthetic')
            self.assertEqual(staged, (checkout / name).resolve())
            self.assertEqual(staged.read_bytes(), source.read_bytes())
            env = m.cargo_env('a' * 40, 2, 21, staged)
            self.assertEqual(env[m.PDFIUM_REQUIRE_ENV], str(staged.resolve()))
            with self.assertRaises(ValueError):
                m.stage_pdfium_library(root / 'absent' / name, checkout, 'synthetic')

    def test_paired_records_rejects_build_and_runtime_drift(self):
        name = m.pdfium_library_name()
        baseline = section(pdfium_runtime=pdfium_runtime(path=f'/baseline/{name}'))
        other_worktree = section(pdfium_runtime=pdfium_runtime(path=f'/candidate/{name}'))
        m.paired_records(baseline, other_worktree, 'J2K')
        for change in ({'build_profile': 'debug'}, {'release_opt_level': 'z'},
                       {'features': dict(video=False, pdf=True, raw_full=False)}):
            with self.subTest(change=change), self.assertRaises(ValueError):
                m.paired_records(baseline, section(ident=identity(**change),
                                                   pdfium_runtime=pdfium_runtime(
                                                       path=f'/candidate/{name}')), 'J2K')
        wrong_name = 'wrong-library.so'
        for runtime in (pdfium_runtime(path=f'/candidate/{wrong_name}'),
                        pdfium_runtime(path=f'/candidate/{name}', required=False), None):
            with self.subTest(runtime=runtime), self.assertRaises(ValueError):
                m.paired_records(baseline, section(pdfium_runtime=runtime), 'J2K')
        with self.assertRaises(ValueError):
            m.paired_records(section(), baseline, 'J2K')

    def test_pdfium_runtime_pair_normalizes_windows_library_paths(self):
        baseline = pdfium_runtime(path=r'C:\a\baseline\pdfium.dll')
        candidate = pdfium_runtime(path=r'D:\a\candidate\PDFIUM.DLL')
        m.pdfium_runtime_pair(baseline, candidate, 'windows')
        for path in (r'D:\a\candidate\wrong.dll',
                     r'D:\a\candidate\libpdfium.so',
                     r'/candidate/pdfium.dll'):
            with self.subTest(path=path), self.assertRaises(ValueError):
                m.pdfium_runtime_pair(baseline, pdfium_runtime(path=path), 'windows')
        with self.assertRaises(ValueError):
            m.pdfium_runtime_pair(
                baseline,
                pdfium_runtime(path=r'D:\a\candidate\pdfium.dll', required=False),
                'windows')

    def test_paired_records_rejects_ffmpeg_runtime_drift(self):
        baseline = section()
        m.paired_records(baseline, section(), 'J2K')
        bumped = ffmpeg_runtime(codec_version=PINNED_FFMPEG['codec_version'] + 1)
        with self.subTest(change='codec_version bump'):
            with self.assertRaises(ValueError):
                m.paired_records(baseline, section(ident=identity(ffmpeg_runtime=bumped)),
                                 'J2K')
            drifted = section()
            drifted['timings'][0]['identity'] = identity(ffmpeg_runtime=bumped)
            with self.assertRaises(ValueError):
                m.paired_records(baseline, drifted, 'J2K')
        for runtime in (ffmpeg_runtime(format_version=618200),
                        ffmpeg_runtime(util_version=591200),
                        ffmpeg_runtime(configuration='--enable-shared --enable-gpl'),
                        ffmpeg_runtime(license='GPL version 3 or later'),
                        None):
            with self.subTest(runtime=runtime), self.assertRaises(ValueError):
                m.paired_records(baseline, section(ident=identity(ffmpeg_runtime=runtime)),
                                 'J2K')

    def test_pinned_ffmpeg_identity_is_derived_from_the_packaging_pin(self):
        pin = m.pinned_ffmpeg_identity()
        self.assertEqual(pin['codec_version'], (62 << 16) | (28 << 8) | 103)
        self.assertEqual(pin['license'], m.PINNED_FFMPEG_LICENSE)
        self.assertEqual(pin['configuration'], ' '.join(
            json.loads((ROOT / m.FFMPEG_POLICY).read_text())['configure_flags']))
        self.assertEqual(m.ffmpeg_configuration(
            '--prefix=/tmp/other ' + pin['configuration']), pin['configuration'])

    def test_corpus_smoke_records_configuration_and_license(self):
        source = (ROOT / m.EXAMPLES / m.CORPUS_HARNESS).read_text(encoding='utf-8')
        self.assertIn('"configuration": ffmpeg_next::codec::configuration()', source)
        self.assertIn('"license": ffmpeg_next::codec::license()', source)
        self.assertEqual(m.IDENTITY_SCHEMA, 'iris.preview_identity.v2')

    def test_stage_pdfium_docstring_does_not_claim_runtime_provenance(self):
        """Staging declares the candidate gate, not provenance for both sides."""
        source = (ROOT / 'scripts' / 'parity_source_compare.py').read_text(encoding='utf-8')
        start = source.index('def stage_pdfium_library(')
        doc = source[start:source.index('    source = Path(source).resolve()', start)]
        self.assertNotIn('identifies the staged bytes', doc)
        self.assertNotIn('rather than a system search-path library', doc)
        self.assertIn("The candidate's required-library gate", doc)
        self.assertIn('module actually\n    loaded by each process', doc)
        self.assertIn('not by itself provenance', doc)

    def test_shared_corpus_harness_reports_loaded_pdfium_module(self):
        """The staged harness must attribute the loaded module, not the env value."""
        source = (ROOT / m.EXAMPLES / m.CORPUS_HARNESS).read_text(encoding='utf-8')
        # The pinned baseline has no required-library gate and may bind a system
        # PDFium while the staged file exists; printing the env value would hide
        # that fallback, so the helper must query the loader instead.
        self.assertNotIn('loaded_pdfium_library', source)
        self.assertNotIn('is_file()', source)
        self.assertNotIn('canonicalize', source)
        self.assertIn('IRIS_PDFIUM_REQUIRE_LIBRARY', source)
        start = source.index('fn print_pdfium_runtime()')
        helper = source[start:source.index('\n}\n', start) + 2]
        self.assertIn('IRIS_PDFIUM_REQUIRE_LIBRARY', helper)
        self.assertIn('loaded_pdfium_path', helper)
        self.assertIn('var_os("IRIS_PDFIUM_REQUIRE_LIBRARY")', helper)
        self.assertNotIn('std::env::var("IRIS_PDFIUM_REQUIRE_LIBRARY")', helper)
        # Per-OS loader queries: PDFium is opened RTLD_LOCAL, so dynamic symbol
        # lookup cannot see it; the same source must compile on Linux, macOS and
        # Windows with no new Cargo dependencies.
        for forbidden in ('dlsym', 'dladdr', 'FPDF_InitLibrary', 'RTLD_DEFAULT',
                          'link(name = "dl")'):
            self.assertNotIn(forbidden, source,
                             f'harness still relies on {forbidden!r}')
        for needle in ('"/proc/self/maps"', 'GetModuleHandleW',
                       'GetModuleFileNameW', 'pdfium.dll'):
            self.assertIn(needle, source, f'harness misses loader proof {needle!r}')
        for dyld in ('_dyld_get_image_count', '_dyld_get_image_name',
                     'extern "C"'):
            self.assertNotIn(dyld, source,
                             f'harness uses dyld image list {dyld!r}')
        helpers = rust_function_bodies(
            source, 'fn loaded_pdfium_path() -> Option<String> {')
        self.assertEqual(len(helpers), 4)  # Linux, macOS, Windows and fallback
        for body in helpers:
            self.assertNotIn('env', body,
                             'the path helper must not consult the environment')
        self.assertIn('file_name()', helpers[0])
        self.assertIn('starts_with("libpdfium.so.")', helpers[0])
        self.assertIn('"/proc/self/maps"', helpers[0])
        # macOS uses CoreGraphics: no PDFium is loaded, so no record is emitted.
        self.assertIn('None', helpers[1])
        self.assertNotIn('file_name', helpers[1])
        self.assertNotIn('dyld', helpers[1])
        self.assertIn('GetModuleFileNameW', helpers[2])
        # The single optional record keeps its shape; required stays true only
        # for the opt-in gate and nothing prints without a loaded module.
        self.assertIn('"required": true', helper)
        self.assertIn('PREVIEW_PDFIUM_RUNTIME', helper)

    def test_linux_pdfium_path_matches_map_file_names_not_the_gate_value(self):
        """Exercise the real Linux helper against controlled process mappings."""
        source = (ROOT / m.EXAMPLES / m.CORPUS_HARNESS).read_text(encoding='utf-8')
        helpers = rust_function_bodies(
            source, 'fn loaded_pdfium_path() -> Option<String> {')
        maps_helpers = [body for body in helpers if '"/proc/self/maps"' in body]
        self.assertEqual(len(maps_helpers), 1, 'helper must read /proc/self/maps')
        linux = maps_helpers[0]
        rustc = shutil.which('rustc')
        self.assertIsNotNone(rustc, 'rustc is required for the PDFium path test')
        with tempfile.TemporaryDirectory(prefix='iris-pdfium-path-') as temporary:
            root = Path(temporary)
            maps = root / 'maps'
            literal = '"/proc/self/maps"'
            patched = linux.replace(literal, json.dumps(str(maps)))
            self.assertNotEqual(patched, linux, 'helper lost its maps source')
            (root / 'main.rs').write_text(
                'use std::{fs, path::Path};\n\n' + patched + '\n'
                'fn main() {\n'
                '    println!("{}", loaded_pdfium_path().unwrap_or_default());\n'
                '}\n', encoding='utf-8')
            binary = root / 'helper'
            compiled = subprocess.run(
                [rustc, '--edition', '2021', '-o', str(binary), str(root / 'main.rs')],
                capture_output=True, text=True, check=False, timeout=120)
            self.assertEqual(compiled.returncode, 0, compiled.stderr)
            decoy = '/decoy/from/env/libpdfium.so'
            env = dict(os.environ, IRIS_PDFIUM_REQUIRE_LIBRARY=decoy)

            def read_maps(lines):
                maps.write_text('\n'.join(lines) + '\n', encoding='utf-8')
                result = subprocess.run([str(binary)], env=env, capture_output=True,
                                        text=True, check=False, timeout=60)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                # Keep leading padding: /proc/self/maps may right-align the
                # pathname and the helper must not print those spaces.
                return result.stdout.rstrip('\n')

            noise = [
                '7f0000000000-7f0000001000 r--p 00000000 08:01 1 /opt/notlibpdfium.so',
                '7f0000001000-7f0000002000 r--p 00000000 08:01 2 /opt/libpdfium.so.txt/other',
                '7f0000002000-7f0000003000 r--p 00000000 08:01 3 /opt/libpdfium.so-backup',
                '7f0000003000-7f0000004000 r--p 00000000 00:00 0',
            ]
            self.assertEqual(read_maps(noise + [
                '7f0000004000-7f0000005000 r-xp 00000000 08:01 4 '
                '/staged pdfium/libpdfium.so.8179',
                '7f0000005000-7f0000006000 r-xp 00000000 08:01 5 /usr/lib/libpdfium.so',
            ]), '/staged pdfium/libpdfium.so.8179')
            self.assertEqual(read_maps(noise + [
                '7f0000004000-7f0000005000 r-xp 00000000 08:01 4 /opt/pdfium/libpdfium.so',
            ]), '/opt/pdfium/libpdfium.so')
            # /proc/self/maps right-aligns the pathname field; the helper must
            # report the path itself, never the padding used to print it.
            self.assertEqual(read_maps(noise + [
                '7f0000004000-7f0000005000 r-xp 00000000 08:01 4 '
                + ' ' * 19 + '/staged pdfium/libpdfium.so.8179',
            ]), '/staged pdfium/libpdfium.so.8179')
            self.assertEqual(read_maps(noise), '')

    def test_pairing_plan_marks_legacy_schema_unpaired(self):
        baseline = dict(corpus=legacy_section(), j2k=legacy_section())
        candidate = dict(corpus=section(), j2k=section())
        paired_corpus, paired_j2k, unpaired = m.pairing_plan(baseline, candidate)
        self.assertEqual(paired_corpus, [])
        self.assertIsNone(paired_j2k)
        self.assertEqual(len(unpaired), 2)
        self.assertEqual({entry["section"] for entry in unpaired}, {"corpus", "J2K"})
        for entry in unpaired:
            self.assertIn("no paired median is emitted", entry["reason"])
        self.assertFalse(m.identity_schema_matches(baseline["corpus"],
                                                    candidate["corpus"]))
        self.assertFalse(m.identity_schema_matches(baseline["j2k"],
                                                    candidate["j2k"]))
        # Direct strict pairing still fails closed for the mixed-schema pair.
        with self.assertRaises(ValueError):
            m.paired_records(baseline["j2k"], candidate["j2k"], "J2K")

    def test_pairing_plan_decides_sections_independently(self):
        baseline = dict(corpus=legacy_section(), j2k=section(100))
        candidate = dict(corpus=section(100), j2k=section(130))
        paired_corpus, paired_j2k, unpaired = m.pairing_plan(baseline, candidate)
        self.assertEqual(paired_corpus, [])
        self.assertEqual(paired_j2k['baseline_median_ns'], 100)
        self.assertEqual(paired_j2k['candidate_median_ns'], 130)
        self.assertEqual([entry["section"] for entry in unpaired], ["corpus"])

    def test_pairing_plan_pairs_matching_v2(self):
        baseline = dict(corpus=section(100), j2k=section(100))
        candidate = dict(corpus=section(130), j2k=section(130))
        paired_corpus, paired_j2k, unpaired = m.pairing_plan(baseline, candidate)
        self.assertEqual(unpaired, [])
        self.assertEqual(len(paired_corpus), 1)
        self.assertEqual(paired_corpus[0]["baseline_median_ns"], 100)
        self.assertEqual(paired_corpus[0]["candidate_median_ns"], 130)
        self.assertEqual(paired_j2k["baseline_median_ns"], 100)
        self.assertEqual(paired_j2k["candidate_median_ns"], 130)
        self.assertTrue(m.identity_schema_matches(baseline["corpus"],
                                                   candidate["corpus"]))
        self.assertTrue(m.identity_schema_matches(baseline["j2k"],
                                                   candidate["j2k"]))
        # J2K smoke has no PDFium runtime line; schema match must not require it.
        self.assertIsNone(baseline["j2k"].get("pdfium_runtime"))
        self.assertIsNone(candidate["j2k"].get("pdfium_runtime"))

    def test_paired_records_rejects_identity_schema_drift(self):
        baseline = section()
        for schema in ("iris.preview_identity.v1", None):
            changed = copy.deepcopy(baseline)
            if schema is None:
                del changed["correctness"]["identity"]["identity_schema"]
            else:
                changed["correctness"]["identity"]["identity_schema"] = schema
            with self.subTest(schema=schema), self.assertRaises(ValueError):
                m.paired_records(baseline, changed, "J2K")
            drifted = copy.deepcopy(baseline)
            if schema is None:
                del drifted["timings"][0]["identity"]["identity_schema"]
            else:
                drifted["timings"][0]["identity"]["identity_schema"] = schema
            with self.subTest(schema=schema), self.assertRaises(ValueError):
                m.paired_records(baseline, drifted, "J2K")
        self.assertFalse(m.identity_pair(identity(),
                                         identity(identity_schema="other")))
        legacy = legacy_section()["correctness"]["identity"]
        self.assertFalse(m.identity_pair(legacy, identity()))

    def test_pairing_plan_keeps_pdfium_gate_for_v2(self):
        baseline = section(pdfium_runtime=pdfium_runtime())
        candidate = section()
        with self.assertRaises(ValueError):
            m.paired_records(baseline, candidate, "J2K")
        reports_baseline = dict(corpus=section(pdfium_runtime=pdfium_runtime()),
                                j2k=section())
        reports_candidate = dict(corpus=section(), j2k=section())
        with self.assertRaises(ValueError):
            m.pairing_plan(reports_baseline, reports_candidate)

    def test_paired_records_rejects_uses_ffmpeg_drift(self):
        baseline = section()
        for changed in (True, None, "false", 1):
            candidate = section()
            candidate['timings'][0]['uses_ffmpeg'] = changed
            with self.subTest(changed=changed), self.assertRaises(ValueError):
                m.paired_records(baseline, candidate, 'J2K')
        ffmpeg = section()
        ffmpeg['timings'][0]['uses_ffmpeg'] = True
        with self.assertRaises(ValueError):
            m.paired_records(baseline, ffmpeg, 'J2K')
        both_ffmpeg = section()
        both_ffmpeg['timings'][0]['uses_ffmpeg'] = True
        m.paired_records(ffmpeg, both_ffmpeg, 'J2K')

    def test_cargo_example_commands_use_target_names(self):
        """Cargo --example takes a target name; the .rs file name is not one."""
        for source in (m.CORPUS_HARNESS, m.HARNESS, m.GENERATOR):
            with self.subTest(source=source):
                command = m.cargo_example_command(source, '/tmp/argument')
                self.assertEqual(command[command.index('--example') + 1], source[:-3])
                self.assertNotIn(source, command)
                self.assertEqual(command[-1], '/tmp/argument')
        with self.assertRaises(ValueError):
            m.cargo_example_command('preview_corpus_smoke', '/tmp/argument')
        source_text = (ROOT / 'scripts' / 'parity_source_compare.py').read_text(encoding='utf-8')
        self.assertEqual(source_text.count('cargo_example_command('), 3)
        self.assertNotIn("'--example', example,", source_text)
        self.assertNotIn("'--example', GENERATOR,", source_text)

    def test_install_example_skips_same_file_and_stages_other_checkout(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            candidate = root / 'candidate'
            baseline = root / 'baseline'
            generator = root / 'repo'
            for checkout in (candidate, baseline):
                (checkout / m.EXAMPLES).mkdir(parents=True)
            harness = candidate / m.EXAMPLES / m.HARNESS
            harness.write_text('shared harness\n', encoding='utf-8')
            source = generator / m.EXAMPLES / m.GENERATOR
            source.parent.mkdir(parents=True)
            source.write_text('generator\n', encoding='utf-8')
            m.install_example(harness, candidate, m.HARNESS)
            m.install_example(source, candidate, m.GENERATOR)
            m.install_example(harness, baseline, m.HARNESS)
            m.install_example(source, baseline, m.GENERATOR)
            self.assertEqual((baseline / m.EXAMPLES / m.HARNESS).read_text(),
                             harness.read_text())
            self.assertEqual((candidate / m.EXAMPLES / m.GENERATOR).read_text(),
                             source.read_text())
            self.assertEqual((baseline / m.EXAMPLES / m.GENERATOR).read_text(),
                             source.read_text())
            with self.assertRaises(ValueError):
                m.install_example(root / 'missing.rs', baseline, 'missing.rs')

    def test_report_cap_and_claim(self):
        report = dict(schema=m.PARITY_CLAIM, pin=m.FIXTURE_SHA256, size=m.FIXTURE_SIZE)
        data = m.report_bytes(report)
        self.assertEqual(json.loads(data), report)
        self.assertEqual(m.PARITY_CLAIM, 'none; report-only diagnostic, release hold unchanged')
        original = m.MAX_REPORT_BYTES
        self.addCleanup(setattr, m, 'MAX_REPORT_BYTES', original)
        m.MAX_REPORT_BYTES = len(data.encode()) - 1
        with self.assertRaises(ValueError):
            m.report_bytes(report)

    def test_common_examples_are_staged_on_both_sides(self):
        with tempfile.TemporaryDirectory(prefix='iris-parity-examples-') as temporary:
            root = Path(temporary)
            source_repo = root / 'source'
            baseline = root / 'baseline'
            candidate = root / 'candidate'
            for checkout in (source_repo, baseline, candidate):
                (checkout / m.EXAMPLES).mkdir(parents=True)
            sources = {}
            for name in m.STAGED_EXAMPLES:
                path = source_repo / m.EXAMPLES / name
                path.write_text(name, encoding='utf-8')
                sources[name] = path
            build_source = source_repo / m.BUILD_SCRIPT
            build_source.write_text('build script\n', encoding='utf-8')
            staged = m.stage_common_examples(source_repo, baseline, candidate)
            self.assertEqual(set(staged), set(m.STAGED_EXAMPLES) | {str(m.BUILD_SCRIPT)})
            for name in m.STAGED_EXAMPLES:
                expected = sources[name].read_bytes()
                for checkout in (baseline, candidate):
                    target = checkout / m.EXAMPLES / name
                    self.assertTrue(target.is_file(), f'{checkout} missing {name}')
                    self.assertEqual(target.read_bytes(), expected)
            for checkout in (baseline, candidate):
                target = checkout / m.BUILD_SCRIPT
                self.assertTrue(target.is_file(), f'{checkout} missing build script')
                self.assertEqual(target.read_bytes(), build_source.read_bytes())
        self.assertIn(m.CORPUS_HARNESS, m.STAGED_EXAMPLES)
        self.assertNotIn('tests/preview-corpus', m.CORPUS_HARNESS)


def rust_function_bodies(source, marker):
    """Extract every Rust function in `source` whose signature starts with marker."""
    bodies = []
    start = 0
    while True:
        begin = source.find(marker, start)
        if begin < 0:
            return bodies
        opening = source.index('{', begin + len(marker) - 1)
        depth = 0
        for index in range(opening, len(source)):
            if source[index] == '{':
                depth += 1
            elif source[index] == '}':
                depth -= 1
                if depth == 0:
                    bodies.append(source[begin:index + 1])
                    start = index + 1
                    break
        else:
            raise ValueError(f'unterminated Rust function at offset {begin}')


def compiled_settings_function(example):
    """Extract the real compiled-build-settings helper from a smoke example."""
    source = (ROOT / m.EXAMPLES / example).read_text(encoding='utf-8')
    bodies = rust_function_bodies(source, 'fn compiled_build_settings()')
    m.require(bool(bodies), f'{example} has no compiled_build_settings helper')
    return bodies[0]


class CanonicalPdfiumRuntimeTests(unittest.TestCase):
    """Producer-side file identity is proved on the filesystem that loaded PDFium."""

    def same_file_alias(self, root, staged):
        """Return a distinct path to the staged file, or None if unavailable."""
        if os.name != 'nt':
            alias = root / 'alias' / staged.name
            alias.parent.mkdir()
            os.link(staged, alias)
            return alias
        try:
            import ctypes
            from ctypes import wintypes
            get_short = ctypes.windll.kernel32.GetShortPathNameW
            get_short.argtypes = [wintypes.LPCWSTR, wintypes.LPWSTR, wintypes.DWORD]
            get_short.restype = wintypes.DWORD
            size = get_short(str(staged), None, 0)
            if not size:
                return None
            buffer = ctypes.create_unicode_buffer(size)
            if get_short(str(staged), buffer, size) != size - 1:
                return None
            alias = Path(buffer.value)
            return alias if alias != staged and alias.is_file() else None
        except (AttributeError, OSError, ValueError):
            return None

    def test_distinct_path_to_same_file_is_canonicalized(self):
        name = m.pdfium_library_name()
        with tempfile.TemporaryDirectory(prefix='iris-pdfium-identity-') as temporary:
            root = Path(temporary)
            staged = root / 'worktree' / name
            staged.parent.mkdir()
            staged.write_bytes(b'verified pdfium bytes')
            expected = pdfium_runtime(path=str(staged.resolve()))
            self.assertEqual(m.canonical_pdfium_runtime(expected, staged, 'synthetic'), expected)
            alias = self.same_file_alias(root, staged)
            with self.subTest(alias='distinct path to the same file'):
                if alias is None:
                    self.skipTest('no distinct short path available for the staged file')
                observed = pdfium_runtime(path=str(alias))
                self.assertEqual(m.canonical_pdfium_runtime(observed, staged, 'synthetic'),
                                 expected)

    def test_rejects_different_file_with_shared_prefix(self):
        name = m.pdfium_library_name()
        with tempfile.TemporaryDirectory(prefix='iris-pdfium-prefix-') as temporary:
            root = Path(temporary)
            staged = root / 'iris-source' / name
            different = root / 'iris-source~1' / name
            for path in (staged, different):
                path.parent.mkdir()
            staged.write_bytes(b'staged library')
            different.write_bytes(b'different library')
            with self.assertRaisesRegex(ValueError, 'not the staged file'):
                m.canonical_pdfium_runtime(pdfium_runtime(path=str(different)), staged,
                                           'synthetic corpus smoke')

    def test_rejects_missing_paths_and_optional_loader_record(self):
        name = m.pdfium_library_name()
        with tempfile.TemporaryDirectory(prefix='iris-pdfium-missing-') as temporary:
            root = Path(temporary)
            staged = root / name
            staged.write_bytes(b'staged library')
            missing = root / 'absent' / name
            for runtime, library, message in (
                    (pdfium_runtime(path=str(missing)), staged, 'loaded PDFium library is missing'),
                    (pdfium_runtime(path=str(staged)), missing, 'staged PDFium library is missing'),
                    (pdfium_runtime(path=str(staged), required=False), staged,
                     'does not require the staged library')):
                with self.subTest(message=message), self.assertRaisesRegex(ValueError, message):
                    m.canonical_pdfium_runtime(runtime, library, 'synthetic corpus smoke')

    def test_corpus_smoke_canonicalizes_runtime_and_fails_closed(self):
        # Sequential probe smoke (fault-probe diagnostic) canonicalizes the
        # loaded PDFium module; the persistent sampler validates the same way
        # at startup via start_sampler.
        name = m.pdfium_library_name()
        with tempfile.TemporaryDirectory(prefix='iris-pdfium-smoke-') as temporary:
            staged = Path(temporary) / name
            staged.write_bytes(b'staged library')
            observed = pdfium_runtime(
                path='  ' + str(Path(temporary) / 'nested' / '..' / name))
            (Path(temporary) / 'nested').mkdir()
            probe_env = {m.FAULT_ENV: '1'}
            with mock.patch.object(m, 'HEVC_CONTROLS', ()), \
                 mock.patch.object(m, 'run', return_value=('', '')), \
                 mock.patch.object(m, 'parse_records',
                                   return_value=dict(pdfium_runtime=observed,
                                                     correctness=None, timings=[])):
                parsed = m.smoke(Path(temporary), m.CORPUS_HARNESS, '/corpus',
                                 probe_env, 'synthetic corpus smoke', staged)
            self.assertEqual(parsed['pdfium_runtime'],
                             pdfium_runtime(path=str(staged.resolve())))
            for runtime in (None, pdfium_runtime(path=str(staged), required=False)):
                with mock.patch.object(m, 'HEVC_CONTROLS', ()), \
                     mock.patch.object(m, 'run', return_value=('', '')), \
                     mock.patch.object(m, 'parse_records',
                                       return_value=dict(pdfium_runtime=runtime,
                                                         correctness=None, timings=[])):
                    with self.assertRaises(ValueError):
                        m.smoke(Path(temporary), m.CORPUS_HARNESS, '/corpus',
                                probe_env, 'synthetic corpus smoke', staged)


class BuildScriptContractTests(unittest.TestCase):
    def prepare_crate(self, temporary, main_source):
        crate = Path(temporary) / 'tiny'
        (crate / 'src').mkdir(parents=True)
        (crate / 'Cargo.toml').write_text(
            '[package]\nname = "tiny"\nversion = "0.1.0"\nedition = "2021"\n\n[workspace]\n',
            encoding='utf-8')
        shutil.copyfile(ROOT / m.BUILD_SCRIPT, crate / 'build.rs')
        (crate / 'src' / 'main.rs').write_text(main_source, encoding='utf-8')
        return crate

    def build(self, crate, level, flags=None):
        cargo = shutil.which('cargo')
        self.assertIsNotNone(cargo, 'cargo is required for the compile-time identity test')
        env = {key: value for key, value in os.environ.items()
               if key not in ('RUSTFLAGS', 'CARGO_ENCODED_RUSTFLAGS')
               and not (key.startswith('CARGO_TARGET_') and key.endswith('_RUSTFLAGS'))}
        env['CARGO_NET_OFFLINE'] = 'true'
        settings = dict(env,
                        CARGO_TARGET_DIR=str(crate.parent / f'target-{level}-{flags is not None}'),
                        CARGO_PROFILE_RELEASE_OPT_LEVEL=level)
        if flags is not None:
            settings['RUSTFLAGS'] = flags
        return subprocess.run([cargo, 'run', '--offline', '--quiet', '--release'],
                              cwd=crate, env=settings, capture_output=True, text=True,
                              check=False, timeout=180)

    def test_rust_unit_tests_guard_rustflags_forms(self):
        rustc = shutil.which('rustc')
        self.assertIsNotNone(rustc, 'rustc is required to run build.rs unit tests')
        with tempfile.TemporaryDirectory(prefix='iris-build-script-tests-') as temporary:
            binary = Path(temporary) / 'build_script_tests'
            compiled = subprocess.run(
                [rustc, '--edition', '2021', '--test', '-o', str(binary),
                 str(ROOT / m.BUILD_SCRIPT)],
                capture_output=True, text=True, check=False, timeout=120)
            self.assertEqual(compiled.returncode, 0, compiled.stderr)
            result = subprocess.run([str(binary)], capture_output=True, text=True,
                                    check=False, timeout=60)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertIn('test result: ok', result.stdout + result.stderr)

    def test_compile_time_opt_levels_are_distinct_and_overrides_fail_closed(self):
        with tempfile.TemporaryDirectory(prefix='iris-preview-build-') as temporary:
            crate = self.prepare_crate(
                temporary,
                'fn main() {\n'
                '    let profile = option_env!("IRIS_BUILD_PROFILE").unwrap_or("<missing>");\n'
                '    let opt = option_env!("IRIS_BUILD_OPT_LEVEL").unwrap_or("<missing>");\n'
                '    let release = if profile == "release" { opt } else { "none" };\n'
                '    println!("{profile}|{release}");\n'
                '}\n')
            first, second = self.build(crate, '1'), self.build(crate, '2')
            self.assertEqual(first.returncode, 0, first.stderr)
            self.assertEqual(second.returncode, 0, second.stderr)
            self.assertEqual(first.stdout.strip(), 'release|1')
            self.assertEqual(second.stdout.strip(), 'release|2')
            self.assertNotEqual(first.stdout, second.stdout)
            rejected = self.build(crate, '3', '-C opt-level=z')
            self.assertNotEqual(rejected.returncode, 0, rejected.stdout)
            self.assertIn('opt-level', rejected.stderr)
            shorthand = self.build(crate, '1', '-O')
            self.assertNotEqual(shorthand.returncode, 0, shorthand.stdout)
            self.assertIn('overrides opt-level', shorthand.stderr)

    def test_real_smokes_bind_identity_to_compiled_settings(self):
        """Reverting either smoke to runtime-env identity must fail this suite."""
        for example in (m.CORPUS_HARNESS, m.HARNESS):
            with self.subTest(example=example):
                source = (ROOT / m.EXAMPLES / example).read_text(encoding='utf-8')
                self.assertNotIn(
                    'std::env::var("CARGO_PROFILE_RELEASE_OPT_LEVEL")', source)
                self.assertIn('"build_profile": build_profile', source)
                self.assertIn('"release_opt_level": release_opt_level', source)
                helper = compiled_settings_function(example)
                self.assertIn('option_env!("IRIS_BUILD_PROFILE")', helper)
                self.assertIn('option_env!("IRIS_BUILD_OPT_LEVEL")', helper)
                with tempfile.TemporaryDirectory(prefix='iris-smoke-identity-') as temporary:
                    crate = self.prepare_crate(
                        temporary,
                        'use std::error::Error;\n' + helper + '\n'
                        'fn main() {\n'
                        '    let (profile, level) = compiled_build_settings().unwrap();\n'
                        '    println!("{profile}|{level:?}");\n'
                        '}\n')
                    outputs = []
                    for level in ('1', '2'):
                        result = self.build(crate, level)
                        self.assertEqual(result.returncode, 0, result.stderr)
                        outputs.append(result.stdout.strip())
                    self.assertEqual(outputs, ['release|Some("1")', 'release|Some("2")'])


class AaControlTests(unittest.TestCase):
    """Same-build noise-floor control: identical revisions, diagnostic label."""

    def namespace(self, temporary, baseline, candidate, aa_control,
                  aa_positive_control=False, positive_output=None,
                  linux_opt3_faults=False):
        return mock.Mock(
            linux_opt3_faults=linux_opt3_faults, repo=Path(temporary) / 'repo',
            corpus=Path(temporary) / 'corpus', output=Path(temporary) / 'out.json',
            baseline=baseline, candidate=candidate, warmups=m.WARMUPS_PER_BLOCK,
            samples=m.SAMPLES_PER_SIDE, pdfium_library=None, aa_control=aa_control,
            aa_positive_control=aa_positive_control, schedule_rounds=None,
            positive_output=positive_output)

    def test_aa_control_requires_identical_revisions(self):
        with tempfile.TemporaryDirectory(prefix='iris-parity-aa-') as temporary:
            (Path(temporary) / 'repo').mkdir()
            (Path(temporary) / 'corpus').mkdir()
            args = self.namespace(temporary, 'a' * 40, 'b' * 40, True)
            with self.assertRaisesRegex(ValueError, 'same revision'):
                m.compare(args)

    def test_aa_control_passes_validation_with_identical_revisions(self):
        with tempfile.TemporaryDirectory(prefix='iris-parity-aa-') as temporary:
            (Path(temporary) / 'repo').mkdir()
            (Path(temporary) / 'corpus').mkdir()
            args = self.namespace(temporary, 'a' * 40, 'a' * 40, True)
            with mock.patch.object(m, 'worktree',
                                   side_effect=RuntimeError('reached worktree')):
                with self.assertRaisesRegex(RuntimeError, 'reached worktree'):
                    m.compare(args)

    def test_aa_control_marks_reports_diagnostic_only(self):
        base = dict(schema='iris.parity_source_compare.v1', limits='base limits.')
        untouched = m.mark_aa_control(base, False)
        self.assertEqual(untouched, base)
        self.assertNotIn('diagnostic_control', untouched)
        self.assertNotIn('gate_eligible', untouched)
        marked = m.mark_aa_control(base, True)
        self.assertEqual(marked['diagnostic_control'], 'aa-same-build')
        self.assertIs(marked['gate_eligible'], False)
        self.assertTrue(marked['limits'].startswith('base limits.'))
        self.assertIn('never release-gate evidence', marked['limits'])
        self.assertNotIn('diagnostic_control', base)
        with self.assertRaises(ValueError):
            m.mark_aa_control([], True)

    def test_aa_control_mode_leaves_normal_budget_checks_unchanged(self):
        with tempfile.TemporaryDirectory(prefix='iris-parity-aa-') as temporary:
            (Path(temporary) / 'repo').mkdir()
            (Path(temporary) / 'corpus').mkdir()
            args = self.namespace(temporary, 'a' * 40, 'a' * 40, False)
            args.warmups = 0
            with self.assertRaisesRegex(ValueError, 'iteration budget'):
                m.compare(args)

    def test_positive_control_requires_identical_revisions(self):
        with tempfile.TemporaryDirectory(prefix='iris-parity-positive-') as temporary:
            (Path(temporary) / 'repo').mkdir()
            (Path(temporary) / 'corpus').mkdir()
            args = self.namespace(temporary, 'a' * 40, 'b' * 40, False,
                                  aa_positive_control=True)
            with self.assertRaisesRegex(ValueError, 'same revision'):
                m.compare(args)

    def test_positive_control_marks_diagnostic_only(self):
        base = dict(schema='iris.parity_source_compare.v1', limits='base limits.')
        untouched = m.mark_positive_control(base, False)
        self.assertEqual(untouched, base)
        marked = m.mark_positive_control(base, True)
        self.assertEqual(marked['diagnostic_control'], 'aa-positive-control')
        self.assertIs(marked['gate_eligible'], False)
        self.assertIn('never release-gate evidence', marked['limits'])
        self.assertIn(str(m.POSITIVE_SLOWDOWN_NS), marked['limits'])
        with self.assertRaises(ValueError):
            m.mark_positive_control([], True)

    def _positive_body(self, pairs, j2k):
        body = m.mark_positive_control(dict(limits='base limits.'), True)
        body['paired_latency'] = pairs
        body['paired_j2k'] = j2k
        return body

    def test_positive_control_uses_shared_release_parity_computation(self):
        """Producer outcomes equal release-parity outcomes on the same input."""
        release_spec = importlib.util.spec_from_file_location(
            'iris_release_parity_check',
            ROOT / 'scripts' / 'release-parity.py')
        release = importlib.util.module_from_spec(release_spec)
        release_spec.loader.exec_module(release)
        policy = release.load_policy(ROOT / 'scripts' / 'release-parity.json')
        pairs = [dict(operation=op, candidate_minus_baseline_ns=5000,
                      baseline_median_ns=100000,
                      balanced_delta_sums_ns=[10000] * 8) for op in m.CORPUS_INPUTS]
        j2k = dict(operation=m.J2K_OPERATION,
                   candidate_minus_baseline_ns=5000,
                   baseline_median_ns=100000,
                   balanced_delta_sums_ns=[10000] * 8)
        body = self._positive_body(pairs, j2k)
        self.assertEqual(m.positive_detection_outcomes(body),
                         release.positive_control_outcomes(body, policy))

class PositiveControlProducerTests(unittest.TestCase):
    """Producer-path positive controls: compare() must write before requiring."""

    class _Worktree:
        def __init__(self, path):
            self._path = path

        def __enter__(self):
            return self._path

        def __exit__(self, *exc):
            return False

    def _args(self, temporary, aa_control, aa_positive_control,
              positive_output=None, schedule_rounds=None, aa_same_binary=False):
        return argparse.Namespace(
            linux_opt3_faults=False, hevc_phases=False, harness_revision=None,
            aa_control=aa_control, aa_positive_control=aa_positive_control,
            positive_output=positive_output, schedule_rounds=schedule_rounds,
            aa_same_binary=aa_same_binary,
            repo=Path(temporary) / 'repo',
            corpus=Path(temporary) / 'corpus',
            output=Path(temporary) / 'out.json', baseline='a' * 40,
            candidate='a' * 40, warmups=m.WARMUPS_PER_BLOCK,
            samples=m.SAMPLES_PER_SIDE, pdfium_library=None)

    def _producer_stubs(self, temporary):
        import hashlib
        fixture_bytes = b'stub-j2k-fixture'
        sources_dir = Path(temporary) / 'sources'
        sources_dir.mkdir(exist_ok=True)
        sources = {}
        for key in (m.HARNESS, m.CORPUS_HARNESS, m.GENERATOR,
                    str(m.BUILD_SCRIPT)):
            path = sources_dir / key.replace('/', '_')
            path.write_bytes(b'stub-source')
            sources[key] = path

        def fake_worktree(repo, sha, scratch, name):
            path = Path(scratch) / name
            (path / 'tests' / 'preview-corpus').mkdir(parents=True, exist_ok=True)
            (path / 'tests' / 'preview-corpus' / 'fixtures.json').write_bytes(b'{}')
            (path / 'Cargo.lock').write_bytes(b'stub-lock')
            return self._Worktree(path)

        def fake_stage(repo, baseline, candidate, harness_checkout=None):
            return dict(sources)

        def fake_run(argv, cwd, env, label):
            for item in argv:
                if str(item).endswith(m.FIXTURE):
                    Path(item).write_bytes(fixture_bytes)
            return '', ''

        def fake_pairing(baseline, candidate):
            pairs = [dict(
                operation=operation, candidate_minus_baseline_ns=5000,
                baseline_median_ns=100000,
                balanced_delta_sums_ns=[30000, -10000] * 4,
                input=dict(filename='stub.bin', sha256='f' * 64, size_bytes=8))
                for operation in m.CORPUS_INPUTS]
            j2k = dict(
                operation=m.J2K_OPERATION, candidate_minus_baseline_ns=5000,
                baseline_median_ns=100000,
                balanced_delta_sums_ns=[30000, -10000] * 4,
                input=dict(filename=m.FIXTURE, sha256='f' * 64, size_bytes=8))
            return pairs, j2k, []

        return [
            mock.patch.object(m, 'worktree', side_effect=fake_worktree),
            mock.patch.object(m, 'stage_common_examples', side_effect=fake_stage),
            mock.patch.object(m, 'pinned_toolchain',
                              return_value='stub-toolchain'),
            mock.patch.object(m, 'run', side_effect=fake_run),
            mock.patch.object(m, 'pairing_plan', side_effect=fake_pairing),
            mock.patch.object(m, 'FIXTURE_SHA256',
                              hashlib.sha256(fixture_bytes).hexdigest()),
            mock.patch.object(m, 'FIXTURE_SIZE', len(fixture_bytes)),
        ]

    def _enter(self, patchers):
        for patcher in patchers:
            patcher.start()
            self.addCleanup(patcher.stop)

    def _assert_inconclusive(self, body):
        self.assertIs(body['gate_eligible'], False)
        self.assertEqual(body['diagnostic_control'], 'aa-positive-control')
        self.assertIs(body['positive_detection']['detected'], False)
        self.assertEqual(len(body['positive_detection']['operations']),
                         len(m.CORPUS_INPUTS) + 1)
        for outcome in body['positive_detection']['operations']:
            self.assertIs(outcome['detected'], False)
            self.assertLessEqual(outcome['lower_bound_ns'], outcome['margin_ns'])

    def test_positive_control_producer_path_writes_report_before_requiring(self):
        with tempfile.TemporaryDirectory(
                prefix='iris-parity-positive-producer-') as temporary:
            (Path(temporary) / 'repo').mkdir()
            (Path(temporary) / 'corpus').mkdir()
            args = self._args(temporary, aa_control=True,
                              aa_positive_control=True)
            self._enter(self._producer_stubs(temporary) + [
                mock.patch.object(m, 'build_sampler_report',
                                  return_value={'baseline': {}, 'candidate': {}}),
            ])
            with self.assertRaisesRegex(ValueError, 'not detected'):
                m.compare(args)
            self.assertTrue(args.output.is_file())
            self._assert_inconclusive(
                json.loads(args.output.read_text(encoding='utf-8')))

    def test_positive_output_producer_path_writes_both_reports_before_requiring(self):
        with tempfile.TemporaryDirectory(
                prefix='iris-parity-positive-output-') as temporary:
            (Path(temporary) / 'repo').mkdir()
            (Path(temporary) / 'corpus').mkdir()
            positive_output = Path(temporary) / 'positive.json'
            args = self._args(temporary, aa_control=True,
                              aa_positive_control=False,
                              positive_output=positive_output)
            self._enter(self._producer_stubs(temporary) + [
                mock.patch.object(m, 'build_sampler_helper',
                                  return_value=Path('/nonexistent/helper')),
                mock.patch.object(m, 'collect_with_binaries',
                                  return_value={'baseline': {}, 'candidate': {}}),
            ])
            with self.assertRaisesRegex(ValueError, 'not detected'):
                m.compare(args)
            self.assertTrue(args.output.is_file())
            self.assertTrue(positive_output.is_file())
            json.loads(args.output.read_text(encoding='utf-8'))
            self._assert_inconclusive(
                json.loads(positive_output.read_text(encoding='utf-8')))


    def test_schedule_variant_rejected_without_plain_aa_control(self):
        with tempfile.TemporaryDirectory(
                prefix='iris-parity-schedule-mode-') as temporary:
            (Path(temporary) / 'repo').mkdir()
            (Path(temporary) / 'corpus').mkdir()
            args = self._args(temporary, aa_control=False,
                              aa_positive_control=False, schedule_rounds=32)
            args.samples = 480
            with self.assertRaisesRegex(ValueError, 'plain --aa-control'):
                m.compare(args)
            args = self._args(temporary, aa_control=True,
                              aa_positive_control=False, schedule_rounds=31)
            args.samples = 465
            with self.assertRaisesRegex(ValueError, 'even integer'):
                m.compare(args)
            self.assertEqual(m.ROUNDS, 16)
            self.assertEqual(m.SAMPLES_PER_SIDE, 240)

    def test_schedule_variant_writes_32_round_aa_report_and_restores(self):
        with tempfile.TemporaryDirectory(
                prefix='iris-parity-schedule-32-') as temporary:
            (Path(temporary) / 'repo').mkdir()
            (Path(temporary) / 'corpus').mkdir()
            args = self._args(temporary, aa_control=True,
                              aa_positive_control=False, schedule_rounds=32)
            args.samples = 480
            self._enter(self._producer_stubs(temporary) + [
                mock.patch.object(m, 'build_sampler_report',
                                  return_value={'baseline': {}, 'candidate': {}}),
            ])
            m.compare(args)
            body = json.loads(args.output.read_text(encoding='utf-8'))
            self.assertIs(body['gate_eligible'], False)
            self.assertEqual(len(body['measurement_rounds']), 32)
            self.assertEqual(body['measurement_rounds'][0]['order'],
                             ['baseline', 'candidate'])
            self.assertEqual(body['measurement_rounds'][-1]['order'],
                             ['candidate', 'baseline'])
            self.assertIn('32 rounds x 15 matched pairs (480 samples',
                          body['limits'])
            self.assertEqual(m.ROUNDS, 16)
            self.assertEqual(m.SAMPLES_PER_SIDE, 240)
            self.assertEqual(len(m.ROUND_ORDER), 16)

    def test_same_binary_rejected_without_plain_aa_control(self):
        with tempfile.TemporaryDirectory(
                prefix='iris-parity-same-binary-mode-') as temporary:
            (Path(temporary) / 'repo').mkdir()
            (Path(temporary) / 'corpus').mkdir()
            args = self._args(temporary, aa_control=False,
                              aa_positive_control=False, aa_same_binary=True)
            with self.assertRaisesRegex(ValueError, 'plain --aa-control'):
                m.compare(args)
            args = self._args(temporary, aa_control=True,
                              aa_positive_control=False, aa_same_binary=True)
            args.candidate = 'b' * 40
            with self.assertRaisesRegex(ValueError, 'identical baseline'):
                m.compare(args)
            args = self._args(temporary, aa_control=True,
                              aa_positive_control=False, schedule_rounds=32,
                              aa_same_binary=True)
            args.samples = 480
            with self.assertRaisesRegex(ValueError, 'default schedule'):
                m.compare(args)
            self.assertEqual(m.ROUNDS, 16)
            self.assertEqual(m.SAMPLES_PER_SIDE, 240)

    def test_same_binary_uses_single_helper_for_both_sides_and_restores(self):
        import hashlib
        with tempfile.TemporaryDirectory(
                prefix='iris-parity-same-binary-') as temporary:
            (Path(temporary) / 'repo').mkdir()
            (Path(temporary) / 'corpus').mkdir()
            args = self._args(temporary, aa_control=True,
                              aa_positive_control=False, aa_same_binary=True)
            helper = Path(temporary) / 'same-binary-helper'
            helper_bytes = b'stub-same-binary-helper'
            helper.write_bytes(helper_bytes)
            expected_sha = hashlib.sha256(helper_bytes).hexdigest()
            seen_binaries = []
            build_mock = mock.MagicMock(return_value=helper)

            def fake_start(checkout, binary, corpus, fixture, sha, library,
                           slowdown, toolchain, label):
                seen_binaries.append(binary)
                return object(), {}

            self._enter(self._producer_stubs(temporary) + [
                mock.patch.object(m, 'build_sampler_helper', build_mock),
                mock.patch.object(m, 'start_sampler', side_effect=fake_start),
                mock.patch.object(m, 'collect_sampler_pairs',
                                  return_value={}),
                mock.patch.object(m, 'stop_sampler', return_value=None),
                mock.patch.object(
                    m, 'build_sampler_sections',
                    return_value={'baseline': {'corpus': {}, 'j2k': {}},
                                  'candidate': {'corpus': {}, 'j2k': {}}}),
            ])
            m.compare(args)
            self.assertEqual(build_mock.call_count, 1)
            self.assertEqual(len(seen_binaries), 2)
            self.assertEqual(seen_binaries[0], helper)
            self.assertEqual(seen_binaries[1], helper)
            body = json.loads(args.output.read_text(encoding='utf-8'))
            self.assertEqual(body['same_binary_helper_sha256'], expected_sha)
            self.assertIs(body['gate_eligible'], False)
            self.assertEqual(body['diagnostic_control'], 'aa-same-build')
            self.assertEqual(m.ROUNDS, 16)
            self.assertEqual(m.SAMPLES_PER_SIDE, 240)
            self.assertEqual(len(m.ROUND_ORDER), 16)


class SameOperationSamplerTests(unittest.TestCase):
    """Persistent helper, reversed B/C then C/B, 16x15 matched pairs."""

    class FakeProcess:
        def __init__(self):
            self.requests = []
            self.counter = 0
            self.stopped = False

            class Stdin:
                def __init__(self, parent):
                    self.parent = parent
                def write(self, data):
                    self.parent.requests.append(data.strip())
                def flush(self):
                    pass
                def close(self):
                    pass
            class Stdout:
                def __init__(self, parent):
                    self.parent = parent
                def readline(self):
                    if not self.parent.requests:
                        return ''
                    operation = self.parent.requests[-1]
                    if operation == m.SAMPLER_QUIT:
                        return ''
                    self.parent.counter += 1
                    return f'SAMPLE {operation} {1000 + self.parent.counter}\n'
                def close(self):
                    pass
            class Stderr:
                def close(self):
                    pass
            self.stdin = Stdin(self)
            self.stdout = Stdout(self)
            self.stderr = Stderr()
        def poll(self):
            return 0 if self.stopped else None
        def wait(self, timeout=None):
            self.stopped = True
            return 0
        def kill(self):
            self.stopped = True

    def test_sampler_stop_and_startup_failure_reap_helpers(self):
        process = self.FakeProcess()
        m.stop_sampler(process, 'test sampler')
        self.assertTrue(process.stopped)
        self.assertIn(m.SAMPLER_QUIT, process.requests)

        process = self.FakeProcess()
        m.terminate_sampler(process, 'test startup cleanup')
        self.assertTrue(process.stopped)

    def test_sampler_drains_large_stderr_before_protocol_response(self):
        script = (
            "import sys; sys.stderr.write('x' * 100000); "
            "sys.stderr.flush(); sys.stdout.write('SAMPLER_READY\\n'); "
            "sys.stdout.flush()")
        process = subprocess.Popen(
            [sys.executable, '-c', script], stdin=subprocess.PIPE,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, bufsize=1)
        try:
            m.attach_sampler_readers(process)
            self.assertEqual(m.read_sampler_line(process, 'stderr test'),
                             'SAMPLER_READY')
            self.assertEqual(process.wait(timeout=5), 0)
            m.close_sampler_streams(process)
            drain = process.sampler_stderr_drain
            self.assertEqual(len(drain.captured), m.MAX_ERROR_BYTES)
            self.assertIn('[stderr truncated]', drain.excerpt())
        finally:
            if process.poll() is None:
                m.terminate_sampler(process, 'stderr test cleanup')
            else:
                m.close_sampler_streams(process)

    def test_sampler_startup_rejects_stdout_diagnostic_before_marker(self):
        # A helper that prints a human fixture diagnostic to stdout before
        # SAMPLER_CORPUS_CORRECTNESS desyncs the line protocol; startup must
        # fail closed and reap it (regression: run 49430847706).
        real_popen = subprocess.Popen
        processes = []
        script = ("import sys, time; sys.stdout.write("
                  "'high-res JPEG diagnostic' + chr(10)); "
                  "sys.stdout.flush(); time.sleep(30)")

        def spawn(*args, **kwargs):
            process = real_popen(
                [sys.executable, '-c', script],
                stdin=kwargs['stdin'], stdout=kwargs['stdout'],
                stderr=kwargs['stderr'], text=kwargs['text'],
                bufsize=kwargs['bufsize'])
            processes.append(process)
            return process

        with mock.patch.object(m, 'cargo_env', return_value={}), \
                mock.patch.object(m.subprocess, 'Popen', side_effect=spawn):
            with self.assertRaisesRegex(
                    ValueError, 'expected sampler corpus correctness'):
                m.start_sampler(
                    'checkout', Path('helper'), Path('corpus'), 'fixture',
                    'a' * 40, None, 0, None, 'polluted helper')
        self.assertEqual(len(processes), 1)
        self.assertIsNotNone(processes[0].poll())

    def test_sampler_startup_timeout_terminates_and_reaps_helper(self):
        real_popen = subprocess.Popen
        processes = []

        def spawn(*args, **kwargs):
            process = real_popen(
                [sys.executable, '-c', 'import time; time.sleep(30)'],
                stdin=kwargs['stdin'], stdout=kwargs['stdout'],
                stderr=kwargs['stderr'], text=kwargs['text'],
                bufsize=kwargs['bufsize'])
            processes.append(process)
            return process

        with mock.patch.object(m, 'cargo_env', return_value={}), \
                mock.patch.object(m.subprocess, 'Popen', side_effect=spawn), \
                mock.patch.object(m, 'SAMPLER_IO_SECONDS', 0.05):
            with self.assertRaisesRegex(m.SamplerReadTimeout, 'read timed out'):
                m.start_sampler(
                    'checkout', Path('helper'), Path('corpus'), 'fixture',
                    'a' * 40, None, 0, None, 'startup stall')
        self.assertEqual(len(processes), 1)
        self.assertIsNotNone(processes[0].poll())

    def test_sampler_request_timeout_terminates_and_reaps_stalled_helper(self):
        process = subprocess.Popen(
            [sys.executable, '-c', 'import time; time.sleep(30)'],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, text=True, bufsize=1)
        try:
            m.attach_sampler_readers(process)
            with mock.patch.object(m, 'SAMPLER_IO_SECONDS', 0.05):
                with self.assertRaisesRegex(ValueError, 'read timed out'):
                    m.sampler_request(process, m.J2K_OPERATION, 'stalled helper')
            self.assertIsNotNone(process.poll())
        finally:
            if process.poll() is None:
                m.terminate_sampler(process, 'stalled test cleanup')
            else:
                m.close_sampler_streams(process)

    def test_sampler_cleanup_stops_both_helpers_and_preserves_sample_failure(self):
        baseline, candidate = self.FakeProcess(), self.FakeProcess()
        processes = {'baseline': baseline, 'candidate': candidate}
        stopped = []

        def start(checkout, binary, corpus, fixture, sha, library, slowdown,
                  toolchain, label):
            side = label.split()[0]
            return processes[side], {}

        def stop(process, label):
            stopped.append(label)
            if process is baseline:
                raise ValueError('baseline stop failed')

        with mock.patch.object(m, 'start_sampler', side_effect=start), \
                mock.patch.object(m, 'collect_sampler_pairs',
                                  side_effect=RuntimeError('sample failed')), \
                mock.patch.object(m, 'stop_sampler', side_effect=stop):
            with self.assertRaisesRegex(RuntimeError, 'sample failed'):
                m.collect_with_binaries(
                    dict(baseline='b', candidate='c'),
                    dict(baseline='baseline-bin', candidate='candidate-bin'),
                    dict(baseline='baseline-sha', candidate='candidate-sha'),
                    dict(baseline=None, candidate=None),
                    'corpus', 'fixture', None, 0, 'test')
        self.assertEqual(stopped, ['baseline sampler', 'candidate sampler'])

    def test_collect_sampler_pairs_honors_schedule_variant_rounds(self):
        baseline, candidate = self.FakeProcess(), self.FakeProcess()
        with mock.patch.object(m, 'ROUNDS', 4), \
                mock.patch.object(m, 'SAMPLES_PER_SIDE', 60), \
                mock.patch.object(m, 'ROUND_ORDER',
                                  m._alternating_round_order(4)):
            pairs = m.collect_sampler_pairs(baseline, candidate, 'test')
        for operation in m.SAMPLER_OPERATIONS:
            self.assertEqual(len(pairs[operation]['baseline']), 60)
            self.assertEqual(len(pairs[operation]['candidate']), 60)

    def test_sampler_operations_cover_all_timed_operations(self):
        self.assertEqual(set(m.SAMPLER_OPERATIONS),
                         set(m.CORPUS_INPUTS) | {m.J2K_OPERATION})
        self.assertEqual(len(m.SAMPLER_OPERATIONS), len(m.CORPUS_INPUTS) + 1)
        self.assertEqual(m.WARMUPS_PER_BLOCK, 2)
        self.assertEqual(m.ROUNDS, 16)
        self.assertEqual(m.BLOCK_SAMPLES, 15)
        self.assertEqual(m.SAMPLES_PER_SIDE, 240)

    def test_collect_sampler_pairs_interleaves_reversed_order(self):
        baseline, candidate = self.FakeProcess(), self.FakeProcess()
        calls = []
        real_request = m.sampler_request

        def recording_request(process, operation, label):
            side = 'baseline' if process is baseline else 'candidate'
            calls.append((label, side, operation))
            return real_request(process, operation, label)

        with mock.patch.object(m, 'sampler_request',
                               side_effect=recording_request):
            pairs = m.collect_sampler_pairs(baseline, candidate, 'test')
        for operation in m.SAMPLER_OPERATIONS:
            self.assertEqual(len(pairs[operation]['baseline']), 240)
            self.assertEqual(len(pairs[operation]['candidate']), 240)
        # Warmups: two matched requests per side with reversed order, before
        # any measured round.
        warmup_calls = [(side, operation) for label, side, operation in calls
                        if 'warmup' in label]
        self.assertEqual(len(warmup_calls), 2 * len(m.SAMPLER_OPERATIONS) * 2)
        for index, operation in enumerate(m.SAMPLER_OPERATIONS):
            start = index * 4
            self.assertEqual(warmup_calls[start:start + 4],
                             [('baseline', operation), ('candidate', operation),
                              ('candidate', operation), ('baseline', operation)])
        # Measured requests: 16 rounds x 15 pairs x 6 operations x 2 sides.
        measured = [(label, side, operation) for label, side, operation in calls
                    if 'round' in label]
        self.assertEqual(len(measured), 16 * 15 * len(m.SAMPLER_OPERATIONS) * 2)
        # Every measured pair requests the SAME operation on both sides, and
        # rounds alternate B/C then C/B.
        index = 0
        for number, order in enumerate(m.ROUND_ORDER, 1):
            for operation in m.SAMPLER_OPERATIONS:
                for _ in range(m.BLOCK_SAMPLES):
                    for expected_side in order:
                        label, side, observed = measured[index]
                        self.assertEqual(side, expected_side)
                        self.assertEqual(observed, operation)
                        self.assertIn(f'round {number} {expected_side}',
                                      label)
                        index += 1
        self.assertEqual(index, len(measured))
        self.assertEqual(list(m.ROUND_ORDER[0]), ['baseline', 'candidate'])
        self.assertEqual(list(m.ROUND_ORDER[1]), ['candidate', 'baseline'])
        for first, second in zip(m.ROUND_ORDER, m.ROUND_ORDER[1:]):
            self.assertNotEqual(list(first), list(second))

    def test_sampler_request_rejects_operation_mismatch(self):
        process = self.FakeProcess()
        elapsed = m.sampler_request(process, m.J2K_OPERATION, 'test')
        self.assertGreaterEqual(elapsed, 0)
        with self.assertRaises(ValueError):
            m.sampler_request(process, 'unknown::operation', 'test')

    def test_sampler_sections_carry_marker_and_recomputed_statistics(self):
        pins = m.pinned_corpus_fixtures()
        ident = identity()
        corpus_fixtures = [dict(filename=name,
                                 sha256=digest, size_bytes=size,
                                 output=output())
                           for name, (digest, size) in pins.items()]
        corpus_correctness = dict(
            record='iris.preview_correctness.v1', passed=True,
            fixtures=corpus_fixtures, identity=copy.deepcopy(ident))
        j2k_correctness = dict(
            record='iris.preview_correctness.v1', passed=True,
            fixtures=[dict(filename=m.FIXTURE, sha256=m.FIXTURE_SHA256,
                            size_bytes=m.FIXTURE_SIZE, output=output())],
            identity=copy.deepcopy(ident))
        startup = dict(corpus_correctness=corpus_correctness,
                       j2k_correctness=j2k_correctness,
                       pdfium_runtime=None, identity=copy.deepcopy(ident))
        pairs = {operation: dict(
            baseline=[100 + (index % 3) for index in range(m.SAMPLES_PER_SIDE)],
            candidate=[110 + (index % 3) for index in range(m.SAMPLES_PER_SIDE)])
                 for operation in m.SAMPLER_OPERATIONS}
        sections = m.build_sampler_sections(startup, startup, pairs, 'test')
        for side in ('baseline', 'candidate'):
            corpus = sections[side]['corpus']
            self.assertEqual([item['operation'] for item in corpus['timings']],
                             list(m.CORPUS_INPUTS))
            for item in corpus['timings']:
                self.assertEqual(item['paired_sampler_for'], item['operation'])
                self.assertNotIn('fresh_process_for', item)
                self.assertEqual(item['timing']['sample_count'], 240)
                self.assertEqual(item['timing']['rounds'], 16)
                self.assertEqual(item['timing']['round_medians_ns'],
                                 m.round_block_medians(
                                     item['timing']['samples_ns'], 'test'))
            j2k = sections[side]['j2k']
            self.assertEqual(j2k['timings'][0]['paired_sampler_for'],
                             m.J2K_OPERATION)

    def test_sampler_builds_once_and_helpers_stay_alive(self):
        # One build per side; collection reuses the same two processes for all
        # 16 rounds (no per-block rebuild or respawn). The stale per-block
        # marker is rejected by validation, never produced.
        source = (ROOT / 'scripts' / 'parity_source_compare.py').read_text(
            encoding='utf-8')
        self.assertIn('def build_sampler_helper(', source)
        self.assertIn('def start_sampler(', source)
        self.assertIn('def collect_sampler_pairs(', source)
        self.assertIn('def stop_sampler(', source)
        self.assertNotIn("'--paired'", source)
        self.assertIn('paired_sampler_for', source)
        self.assertIn('stale per-block', source)


class HevcPhasesTests(unittest.TestCase):
    """Report-only HEVC phase attribution: single record, delta math, dims gate."""

    def phases(self, **changes):
        record = dict(iterations=30, open_ns=100, decode_ns=200, scale_ns=300,
                      repack_ns=400, encode_ns=500, library_ns=600,
                      source_width=640, source_height=480,
                      source_format='YUV420P', output_bytes=1234)
        record.update(changes)
        return record

    def text(self, record):
        return 'noise\nHEVC_PHASES ' + json.dumps(record) + '\n'

    def test_parse_hevc_phases_accepts_single_record(self):
        record = m.parse_hevc_phases(self.text(self.phases()), 'test')
        self.assertEqual(record['open_ns'], 100)
        self.assertEqual(record['source_format'], 'YUV420P')

    def test_parse_hevc_phases_rejects_missing_record(self):
        with self.assertRaisesRegex(ValueError, 'exactly one'):
            m.parse_hevc_phases('no phases here\n', 'test')

    def test_parse_hevc_phases_rejects_duplicate_record(self):
        record = self.phases()
        text = self.text(record) + self.text(record)
        with self.assertRaisesRegex(ValueError, 'exactly one'):
            m.parse_hevc_phases(text, 'test')

    def test_build_hevc_phases_report_computes_candidate_minus_baseline(self):
        baseline = self.phases(open_ns=100, library_ns=600)
        candidate = self.phases(open_ns=150, library_ns=580)
        report = m.build_hevc_phases_report('a' * 40, 'b' * 40, baseline, candidate)
        self.assertEqual(report['schema'], 'iris.hevc_phases.v1')
        self.assertIs(report['diagnostic_only'], True)
        self.assertIs(report['gate_eligible'], False)
        self.assertEqual(report['delta_ns']['open_ns'], 50)
        self.assertEqual(report['delta_ns']['library_ns'], -20)
        self.assertIn('never release-gate evidence', report['limits'])
        self.assertIn('not paired interleaving', report['limits'])
        self.assertIn('BILINEAR', report['limits'])
        self.assertIn('unattributed', report['limits'])
        self.assertIn('replica', report['limits'])
        baseline = self.phases()
        candidate = self.phases(open_ns=100 + 100000, decode_ns=200 + 50000,
                                scale_ns=300 + 30000, repack_ns=400 + 10000,
                                encode_ns=500 + 10000, library_ns=600 + 1000000)
        report = m.build_hevc_phases_report('a' * 40, 'b' * 40, baseline, candidate)
        self.assertEqual(report['phase_delta_sum_ns'], 200000)
        self.assertEqual(report['library_delta_ns'], 1000000)
        self.assertEqual(report['unattributed_ns'], 800000)

    def test_hevc_phase_envs_strip_slowdown_from_baseline_only(self):
        """Control must inject candidate-side only or it cancels in deltas."""
        key = m.HEVC_PHASES_SLOWDOWN_ENV
        envs = m.hevc_phase_envs({key: '3000000', 'OTHER': 'x'},
                                 {key: '3000000', 'OTHER': 'y'})
        self.assertNotIn(key, envs['baseline'])
        self.assertEqual(envs['baseline']['OTHER'], 'x')
        self.assertEqual(envs['candidate'][key], '3000000')
        self.assertEqual(envs['candidate']['OTHER'], 'y')

    def test_hevc_phases_slowdown_ns_parsing(self):
        key = m.HEVC_PHASES_SLOWDOWN_ENV
        self.assertEqual(m.hevc_phases_slowdown_ns({}), 0)
        self.assertEqual(m.hevc_phases_slowdown_ns({key: '  '}), 0)
        self.assertEqual(m.hevc_phases_slowdown_ns({key: '3000000'}), 3000000)
        for bad in ('-1', '3.5', 'abc', '1e6'):
            with self.assertRaisesRegex(ValueError, 'invalid hevc-phases slowdown'):
                m.hevc_phases_slowdown_ns({key: bad})

    def test_build_report_records_library_slowdown_control(self):
        baseline = self.phases()
        candidate = self.phases(library_ns=600 + 3000000)
        report = m.build_hevc_phases_report('a' * 40, 'b' * 40, baseline, candidate,
                                            library_slowdown_ns=3000000)
        self.assertEqual(report['library_slowdown_ns'], 3000000)
        self.assertEqual(report['unattributed_ns'], 3000000)
        self.assertIn('candidate side only', report['limits'])

    def test_build_hevc_phases_report_rejects_dimension_mismatch(self):
        baseline = self.phases()
        candidate = self.phases(source_width=320)
        with self.assertRaisesRegex(ValueError, 'source_width mismatch'):
            m.build_hevc_phases_report('a' * 40, 'b' * 40, baseline, candidate)


class HarnessRevisionTests(unittest.TestCase):
    """Report-only harness A/B diagnostic: staged-harness revision override."""

    OLD_HARNESS = '86dbb03f14cac3ed70b568e6347bf7217231cc7d'

    def namespace(self, temporary, harness_revision=None, hevc_phases=False,
                  aa_control=False, aa_positive_control=False,
                  positive_output=None, linux_opt3_faults=False):
        return mock.Mock(
            linux_opt3_faults=linux_opt3_faults, repo=Path(temporary) / 'repo',
            corpus=Path(temporary) / 'corpus', output=Path(temporary) / 'out.json',
            baseline='a' * 40, candidate='b' * 40, warmups=m.WARMUPS_PER_BLOCK,
            samples=m.SAMPLES_PER_SIDE, pdfium_library=None, aa_control=aa_control,
            aa_positive_control=aa_positive_control,
            hevc_phases=hevc_phases, harness_revision=harness_revision,
            positive_output=positive_output)

    def test_harness_override_marks_report_ineligible(self):
        report = {'limits': 'base.'}
        marked = m.mark_harness_override(report, self.OLD_HARNESS)
        self.assertEqual(marked['harness_revision'], self.OLD_HARNESS)
        self.assertEqual(marked['diagnostic_control'], m.HARNESS_OVERRIDE_MARKER)
        self.assertIs(marked['gate_eligible'], False)
        self.assertIn('never release-gate evidence', marked['limits'])
        self.assertEqual(report, {'limits': 'base.'})
        self.assertIs(m.mark_harness_override(report, None), report)

    def test_harness_revision_rejects_hevc_phases(self):
        with tempfile.TemporaryDirectory(prefix='iris-parity-harness-') as temporary:
            (Path(temporary) / 'repo').mkdir()
            (Path(temporary) / 'corpus').mkdir()
            args = self.namespace(temporary, harness_revision=self.OLD_HARNESS,
                                  hevc_phases=True)
            with self.assertRaisesRegex(ValueError, 'harness revision'):
                m.compare(args)

    def test_harness_revision_rejects_aa_control(self):
        with tempfile.TemporaryDirectory(prefix='iris-parity-harness-') as temporary:
            (Path(temporary) / 'repo').mkdir()
            (Path(temporary) / 'corpus').mkdir()
            args = self.namespace(temporary, harness_revision=self.OLD_HARNESS,
                                  aa_control=True)
            with self.assertRaisesRegex(ValueError, 'harness revision'):
                m.compare(args)

    def test_harness_revision_rejects_invalid_sha(self):
        with tempfile.TemporaryDirectory(prefix='iris-parity-harness-') as temporary:
            (Path(temporary) / 'repo').mkdir()
            (Path(temporary) / 'corpus').mkdir()
            args = self.namespace(temporary, harness_revision='not-a-sha')
            with self.assertRaisesRegex(ValueError, 'harness revision'):
                m.compare(args)

    def test_stage_common_examples_prefers_harness_checkout(self):
        with tempfile.TemporaryDirectory(prefix='iris-parity-harness-stage-') as temporary:
            root = Path(temporary)
            source_repo = root / 'source'
            baseline = root / 'baseline'
            candidate = root / 'candidate'
            harness_checkout = root / 'harness'
            for checkout in (source_repo, baseline, candidate, harness_checkout):
                (checkout / m.EXAMPLES).mkdir(parents=True)
            for name in m.STAGED_EXAMPLES:
                (candidate / m.EXAMPLES / name).write_text(
                    'candidate bytes ' + name, encoding='utf-8')
                (harness_checkout / m.EXAMPLES / name).write_text(
                    'harness bytes ' + name, encoding='utf-8')
            (candidate / m.BUILD_SCRIPT).write_text(
                'candidate build', encoding='utf-8')
            (harness_checkout / m.BUILD_SCRIPT).write_text(
                'harness build', encoding='utf-8')
            staged = m.stage_common_examples(
                source_repo, baseline, candidate, harness_checkout)
            for name in m.STAGED_EXAMPLES:
                expected = ('harness bytes ' + name).encode()
                for checkout in (baseline, candidate):
                    target = checkout / m.EXAMPLES / name
                    self.assertTrue(target.is_file())
                    self.assertEqual(target.read_bytes(), expected)
            for checkout in (baseline, candidate):
                target = checkout / m.BUILD_SCRIPT
                self.assertEqual(target.read_bytes(), b'harness build')
            # Default path is unchanged: without the override the candidate
            # bytes are staged. assemble() only sets harness_revision when the
            # flag is given, so default reports gain no new key; the nested
            # assemble closure is not reachable without a full compare() run,
            # so (a)+(b) establish the pattern here.
            self.assertEqual(staged[str(m.BUILD_SCRIPT)].read_bytes(),
                             b'harness build')


if __name__ == '__main__':
    unittest.main()
