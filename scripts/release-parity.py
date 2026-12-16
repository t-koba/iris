#!/usr/bin/env python3
"""Offline release gate for same-source paired parity evidence.

Consumes three bounded reports from scripts/parity_source_compare.py, one per
platform, and verifies source/revision/harness binding, strict identity with
required default preview features, the declared (B/C, C/B) x8 round
alternation, per-section correctness success with J2K timing output linkage,
and recomputed statistics from 240 chronological samples per side with sixteen
block medians. Reports carrying a non-passed status/verdict/result or an
unknown/unavailable runtime marker stay unknown and never satisfy the gate. The gate averages eight
order-balanced estimates (each opposite-order pair contributes (d0+d1)/2) and
compares the two-sided equivalence interval against the configured margin:
the mean estimate plus or minus t_critical_df7 times its standard error over
the 8 estimates versus min_relative_effect times the baseline median. Only a
demonstrated slowdown -- the directional lower bound above the margin --
fails the gate, as do malformed, incorrect or otherwise invalid evidence. An
upper bound above the margin with the lower bound at or below it is reported
as inconclusive timing, never claimed as parity and never a pass on its own;
a wide bound from high variance or any insufficient rounds/data stays
inconclusive for the same reason. That schedule
cancels a shared timing-drift component when its increments across the two
reversed-order rounds are approximately equal (as with a locally linear
profile under symmetric timing), not arbitrary monotone or curved drift;
curvature can leave a systematic residual above the configured 2% margin.
The margin is a policy threshold, not a measured bound on runner noise, and an
inconclusive outcome means only that equivalence was not demonstrated, not
that the candidate caused a slowdown. The pooled median delta is reported for
audit, not gated. This verifier makes no parity claim of its own, runs no builds
and writes nothing.
"""

import argparse
import json
import math
from pathlib import Path
import re
import shlex
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from parity_source_compare import (  # noqa: E402
    AA_CONTROL_MARKER, BASELINE_SHA, BLOCK_SAMPLES, BUILD_SCRIPT, CORPUS_HARNESS, EXAMPLES,
    POSITIVE_CONTROL_MARKER, POSITIVE_SLOWDOWN_NS,
    FIXTURE, FIXTURE_SHA256, FIXTURE_SIZE, HEVC_CONTROLS, digest,
    HARNESS, IDENTITY_SCHEMA, J2K_OPERATION, PARITY_CLAIM, PREVIEW_OPERATIONS, ROUNDS,
    SAMPLES_PER_SIDE, WARMUPS_PER_BLOCK, WINDOWS_FFMPEG_FORBIDDEN_FLAGS,
    WINDOWS_FFMPEG_REQUIRED_FLAGS, ffmpeg_configuration, measurement_rounds,
    pairing_plan, percentile, pinned_ffmpeg_identity, report_path, report_path_parts,
    require, timing_statistics, validate_exported_section,
)
from product_build_profile import load as load_product_profiles  # noqa: E402

ROOT = Path(__file__).resolve().parents[1]
REPORT_SCHEMA = "iris.parity_source_compare.v1"
PLATFORMS = ("linux", "macos", "windows")
PLATFORM_IDENTITY = {
    "linux": {"target_os": "linux", "runner_os": "Linux"},
    "macos": {"target_os": "macos", "runner_os": "macOS"},
    "windows": {"target_os": "windows", "runner_os": "Windows"},
}
POLICY_KEYS = {
    "schema", "baseline_sha", "required_platforms", "platform_identity",
    "required_operations", "required_features", "warmups", "samples", "rounds",
    "alpha", "significance_family_size", "t_critical_df7", "min_relative_effect",
    "policy_rationale", "max_report_bytes",
}
FORBIDDEN_VERDICT_KEYS = frozenset({"status", "verdict", "result"})
UNKNOWN_TOKENS = frozenset({"unknown", "unavailable"})
SHA_PATTERN = re.compile(r"(?:[0-9a-f]{40}|[0-9a-f]{64})\Z")
MAX_POLICY_BYTES = 65536


def exact_int(value, expected, label):
    require(type(value) is int and value == expected, f"invalid policy {label}")


def betacf(a, b, x):
    """Continued fraction for the incomplete beta function (Numerical Recipes)."""
    require(type(a) in (int, float) and type(b) in (int, float)
            and type(x) in (int, float)
            and a > 0 and b > 0 and 0 <= x <= 1, "invalid beta inputs")
    if isinstance(a, bool) or isinstance(b, bool) or isinstance(x, bool):
        raise ValueError("invalid beta inputs")
    max_iter, eps, tiny = 200, 3e-14, 1e-300
    qab, qap, qam = a + b, a + 1.0, a - 1.0
    c = 1.0
    d = 1.0 - qab * x / qap
    if abs(d) < tiny:
        d = tiny
    d = 1.0 / d
    result = d
    for step in range(1, max_iter + 1):
        two_step = 2 * step
        aa = step * (b - step) * x / ((qam + two_step) * (a + two_step))
        d = 1.0 + aa * d
        if abs(d) < tiny:
            d = tiny
        c = 1.0 + aa / c
        if abs(c) < tiny:
            c = tiny
        d = 1.0 / d
        result *= d * c
        aa = -(a + step) * (qab + step) * x / ((a + two_step) * (qap + two_step))
        d = 1.0 + aa * d
        if abs(d) < tiny:
            d = tiny
        c = 1.0 + aa / c
        if abs(c) < tiny:
            c = tiny
        d = 1.0 / d
        delta = c * d
        result *= delta
        if abs(delta - 1.0) < eps:
            break
    return result


def regularized_incomplete_beta(a, b, x):
    """Regularized incomplete beta I_x(a, b) via the continued fraction."""
    require(type(a) in (int, float) and type(b) in (int, float)
            and type(x) in (int, float)
            and a > 0 and b > 0 and 0 <= x <= 1, "invalid beta inputs")
    if isinstance(a, bool) or isinstance(b, bool) or isinstance(x, bool):
        raise ValueError("invalid beta inputs")
    if x == 0.0 or x == 1.0:
        return x
    if x < (a + 1.0) / (a + b + 2.0):
        front = math.exp(math.lgamma(a + b) - math.lgamma(a) - math.lgamma(b)
                         + a * math.log(x) + b * math.log(1.0 - x))
        return front * betacf(a, b, x) / a
    front = math.exp(math.lgamma(a + b) - math.lgamma(a) - math.lgamma(b)
                     + a * math.log(x) + b * math.log(1.0 - x))
    return 1.0 - front * betacf(b, a, 1.0 - x) / b


def student_t_survival(value, df):
    """One-sided P[T_df >= value] for Student t with df degrees of freedom."""
    require(type(value) in (int, float) and value >= 0, "invalid t value")
    if isinstance(value, bool):
        raise ValueError("invalid t value")
    require(type(df) is int and df > 0, "invalid t degrees of freedom")
    if value == 0:
        return 0.5
    x = df / (df + value * value)
    return 0.5 * regularized_incomplete_beta(df / 2.0, 0.5, x)


def t_critical(alpha, family_size, df):
    """Smallest t with survival <= alpha/family_size, found by bisection."""
    require(type(alpha) is float and 0 < alpha < 1
            and type(family_size) is int and family_size > 0,
            "invalid t policy inputs")
    require(type(df) is int and df > 0, "invalid t degrees of freedom")
    target = alpha / family_size
    low, high = 0.0, 1.0
    while student_t_survival(high, df) > target:
        high *= 2.0
        require(high < 1e6, "t critical search did not converge")
    for _ in range(100):
        mid = (low + high) / 2.0
        if student_t_survival(mid, df) <= target:
            high = mid
        else:
            low = mid
    return high


def equivalence_upper_bound_ns(balanced, t_critical):
    """One-sided upper bound on the order-balanced mean paired effect.

    ``balanced`` holds the recomputed order-balanced sums
    ``[d0+d1, d2+d3, ...]`` in nanoseconds; each opposite-order pair
    contributes one estimate ``value / 2.0``. The bound is the mean estimate
    plus ``t_critical`` times its standard error over the ``n`` estimates
    (``sd / sqrt(n)`` with ``n - 1`` degrees of freedom). A zero-variance
    profile carries no sampling uncertainty, so the bound equals the mean.
    Callers compare the bound against the configured absolute margin
    (``min_relative_effect * baseline_median_ns``); how that comparison
    gates is decided by the caller (see ``check_pairs``).
    """
    require(type(balanced) is list and len(balanced) >= 2
            and all(type(value) is int for value in balanced),
            "invalid balanced sums for equivalence bound")
    require(type(t_critical) is float and t_critical > 0,
            "invalid equivalence t multiplier")
    mean, _lower, upper, deviation = _balanced_bounds_ns(balanced, t_critical)
    return mean, upper, deviation


def _balanced_bounds_ns(balanced, t_critical):
    """Mean, directional lower bound, upper bound and sd over balanced estimates.

    The lower bound mirrors the upper bound in the slowdown direction
    (``mean - t_critical * sd / sqrt(n)``); a zero-variance profile carries
    no sampling uncertainty, so both bounds equal the mean.
    """
    require(type(balanced) is list and len(balanced) >= 2
            and all(type(value) is int for value in balanced),
            "invalid balanced sums for equivalence bound")
    require(type(t_critical) is float and t_critical > 0,
            "invalid equivalence t multiplier")
    count = len(balanced)
    estimates = [value / 2.0 for value in balanced]
    mean = sum(estimates) / count
    if all(estimate == mean for estimate in estimates):
        return mean, mean, mean, 0.0
    variance = sum((estimate - mean) ** 2 for estimate in estimates) / (count - 1)
    deviation = math.sqrt(variance)
    margin_of_error = t_critical * (deviation / math.sqrt(count))
    return mean, mean - margin_of_error, mean + margin_of_error, deviation


def _require_control_coverage(pairs, j2k, policy, label):
    """Require a complete, policy-shaped measurement set for diagnostics.

    Both control summaries must refuse partial or incompatible runs instead
    of reporting calibrated-looking bounds over whichever rows are present:
    the configured corpus operations exactly once, the J2K identity in its
    own slot, and the configured number of order-balanced estimates
    (``rounds // 2``) on every operation.
    """
    required = policy.get('required_operations')
    require(type(required) is list and required
            and all(type(name) is str and name for name in required),
            f'invalid {label} required operations in policy')
    rounds = policy.get('rounds')
    require(type(rounds) is int and rounds % 2 == 0 and rounds // 2 >= 2,
            f'invalid {label} rounds in policy')
    expected = rounds // 2
    operations = [pair.get('operation') for pair in pairs]
    require(all(type(name) is str and name for name in operations)
            and len(operations) == len(required)
            and set(operations) == set(required),
            f'invalid {label} operation set')
    require(j2k.get('operation') == J2K_OPERATION,
            f'invalid {label} J2K operation')
    for pair in pairs + [j2k]:
        balanced = pair.get('balanced_delta_sums_ns')
        require(type(balanced) is list and len(balanced) == expected,
                f'invalid {label} balanced estimate count for '
                f'{pair.get("operation")}')


def aa_control_summary(report, policy):
    """Diagnostic-only noise-floor summary for a same-build A/A control report.

    Recomputes the gate's equivalence statistics (equivalence_upper_bound_ns over
    the order-balanced sums with the policy t multiplier) per paired operation and
    reports effect/sd/upper-bound against the policy margin. Exceeding the margin
    is reported, never raised: an A/A control is a diagnostic, not gate evidence.
    Malformed diagnostic input still fails closed.
    """
    require(type(report) is dict, 'invalid A/A control report')
    require(report.get('diagnostic_control') == AA_CONTROL_MARKER,
            'report is not an A/A same-build control')
    require(type(policy) is dict, 'invalid A/A policy')
    multiplier = policy.get('t_critical_df7')
    require(type(multiplier) is float and multiplier > 0, 'invalid policy t multiplier')
    relative = policy.get('min_relative_effect')
    require(type(relative) is float and relative > 0, 'invalid policy relative margin')
    pairs = report.get('paired_latency')
    require(type(pairs) is list and pairs
            and all(type(pair) is dict for pair in pairs),
            'invalid A/A paired latency')
    j2k = report.get('paired_j2k')
    require(type(j2k) is dict, 'invalid A/A paired J2K')
    _require_control_coverage(pairs, j2k, policy, 'A/A control')
    summary = []
    for pair in pairs + [j2k]:
        operation = pair.get('operation')
        balanced = pair.get('balanced_delta_sums_ns')
        baseline = pair.get('baseline_median_ns')
        require(type(operation) is str and operation, 'invalid A/A operation')
        require(type(balanced) is list and len(balanced) >= 2
                and all(type(value) is int for value in balanced),
                f'invalid A/A balanced sums for {operation}')
        require(type(baseline) is int and baseline > 0,
                f'invalid A/A baseline median for {operation}')
        effect, upper, deviation = equivalence_upper_bound_ns(balanced, multiplier)
        margin = relative * baseline
        summary.append(dict(operation=operation, baseline_median_ns=baseline,
                            effect_ns=effect, sd_ns=deviation,
                            upper_bound_ns=upper, margin_ns=margin,
                            within_margin=upper <= margin))
    return summary


def positive_control_outcomes(report, policy):
    """Shared positive-control detection computation; non-raising on measurement.

    Applies the same validation as the summary (report shape, positive-control
    marker, gate ineligibility, policy thresholds, paired latency/J2K shape and
    per-operation fields) and recomputes the gate's equivalence statistics with
    the unchanged policy thresholds. A non-positive pooled median delta or a
    directional lower bound at or below the policy margin yields
    ``detected=False`` for that operation instead of raising; malformed input
    still fails closed. A non-int delta type stays a validation failure, as
    before.
    """
    require(type(report) is dict, 'invalid positive-control report')
    require(report.get('diagnostic_control') == POSITIVE_CONTROL_MARKER,
            'report is not a positive control')
    require(report.get('gate_eligible') is False,
            'positive-control report must not be gate eligible')
    require(type(policy) is dict, 'invalid positive-control policy')
    multiplier = policy.get('t_critical_df7')
    require(type(multiplier) is float and multiplier > 0,
            'invalid policy t multiplier')
    relative = policy.get('min_relative_effect')
    require(type(relative) is float and relative > 0,
            'invalid policy relative margin')
    pairs = report.get('paired_latency')
    require(type(pairs) is list and pairs
            and all(type(pair) is dict for pair in pairs),
            'invalid positive-control paired latency')
    j2k = report.get('paired_j2k')
    require(type(j2k) is dict, 'invalid positive-control paired J2K')
    _require_control_coverage(pairs, j2k, policy, 'positive control')
    outcomes = []
    for pair in pairs + [j2k]:
        operation = pair.get('operation')
        balanced = pair.get('balanced_delta_sums_ns')
        baseline = pair.get('baseline_median_ns')
        delta = pair.get('candidate_minus_baseline_ns')
        require(type(operation) is str and operation,
                'invalid positive-control operation')
        require(type(balanced) is list and len(balanced) >= 2
                and all(type(value) is int for value in balanced),
                f'invalid positive-control balanced sums for {operation}')
        require(type(baseline) is int and baseline > 0,
                f'invalid positive-control baseline median for {operation}')
        require(type(delta) is int,
                f'positive control not detected for {operation}')
        effect, lower, upper, deviation = _balanced_bounds_ns(
            balanced, multiplier)
        margin = relative * baseline
        detected = delta > 0 and lower > margin
        outcomes.append(dict(operation=operation, baseline_median_ns=baseline,
                             effect_ns=effect, sd_ns=deviation,
                             lower_bound_ns=lower,
                             upper_bound_ns=upper, margin_ns=margin,
                             within_margin=upper <= margin,
                             detected=detected,
                             candidate_minus_baseline_ns=delta))
    return outcomes


def positive_control_summary(report, policy):
    """Diagnostic-only positive-control summary; verifies the injected slowdown.

    Requires the positive-control marker (never gate evidence) and recomputes
    the gate's equivalence statistics with the unchanged policy thresholds.
    Detection is positive evidence in the slowdown direction: every paired
    operation's directional lower bound (effect minus t times its standard
    error) must exceed the policy margin. An upper bound above the margin
    alone proves nothing, since high variance can produce it from noise, so
    a near-zero effect with wide dispersion stays inconclusive and this
    raises fail-closed. Malformed input also fails closed.
    """
    outcomes = positive_control_outcomes(report, policy)
    for outcome in outcomes:
        operation = outcome['operation']
        delta = outcome['candidate_minus_baseline_ns']
        if type(delta) is int and delta > 0:
            message = (f'positive control not detected for {operation}: '
                       f"lower bound {outcome['lower_bound_ns']:.3f}ns "
                       f"does not exceed margin {outcome['margin_ns']:.3f}ns")
        else:
            message = f'positive control not detected for {operation}'
        require(outcome['detected'] is True, message)
    return [dict(operation=outcome['operation'],
                 baseline_median_ns=outcome['baseline_median_ns'],
                 effect_ns=outcome['effect_ns'], sd_ns=outcome['sd_ns'],
                 lower_bound_ns=outcome['lower_bound_ns'],
                 upper_bound_ns=outcome['upper_bound_ns'],
                 margin_ns=outcome['margin_ns'],
                 within_margin=outcome['within_margin'],
                 detected=outcome['detected'])
            for outcome in outcomes]


def load_policy(path):
    data = path.read_bytes()
    require(len(data) <= MAX_POLICY_BYTES, "policy exceeds byte budget")
    policy = json.loads(data.decode("utf-8"))
    require(type(policy) is dict and set(policy) == POLICY_KEYS,
            "invalid release parity policy shape")
    exact_int(policy["schema"], 1, "schema")
    require(type(policy["baseline_sha"]) is str
            and SHA_PATTERN.fullmatch(policy["baseline_sha"]) is not None
            and policy["baseline_sha"] == BASELINE_SHA, "invalid policy baseline_sha")
    platforms = policy["required_platforms"]
    require(type(platforms) is list and len(platforms) == len(PLATFORMS)
            and all(type(item) is str for item in platforms)
            and set(platforms) == set(PLATFORMS), "invalid policy required_platforms")
    identity = policy["platform_identity"]
    require(type(identity) is dict and set(identity) == set(PLATFORMS),
            "invalid policy platform_identity")
    for platform in PLATFORMS:
        require(type(identity[platform]) is dict
                and set(identity[platform]) == {"target_os", "runner_os"}
                and identity[platform] == PLATFORM_IDENTITY[platform],
                f"invalid policy platform_identity for {platform}")
    operations = policy["required_operations"]
    require(type(operations) is list and len(operations) == len(PREVIEW_OPERATIONS)
            and all(type(item) is str for item in operations)
            and set(operations) == set(PREVIEW_OPERATIONS),
            "invalid policy required_operations")
    features = policy["required_features"]
    require(type(features) is dict and set(features) == {"video", "pdf", "raw_full"}
            and all(type(value) is bool and value is True
                    for value in features.values()),
            "invalid policy required_features")
    exact_int(policy["warmups"], WARMUPS_PER_BLOCK, "warmups")
    exact_int(policy["samples"], SAMPLES_PER_SIDE, "samples")
    exact_int(policy["rounds"], ROUNDS, "rounds")
    require(ROUNDS * BLOCK_SAMPLES == SAMPLES_PER_SIDE, "invalid paired sample budget")
    require(type(policy["alpha"]) is float and policy["alpha"] == 0.05,
            "invalid policy alpha")
    exact_int(policy["significance_family_size"], 18, "significance_family_size")
    require(policy["rounds"] % 2 == 0 and policy["rounds"] // 2 >= 2,
            "invalid policy rounds")
    rounds_df = policy["rounds"] // 2 - 1
    require(type(policy["t_critical_df7"]) is float and policy["t_critical_df7"] > 0,
            "invalid policy t_critical_df7")
    expected_critical = t_critical(policy["alpha"],
                                   policy["significance_family_size"], rounds_df)
    require(abs(policy["t_critical_df7"] - expected_critical) < 1e-9,
            "invalid policy t_critical_df7")
    require(type(policy["min_relative_effect"]) is float
            and policy["min_relative_effect"] == 0.02,
            "invalid policy min_relative_effect")
    require(type(policy["policy_rationale"]) is str and policy["policy_rationale"].strip(),
            "invalid policy policy_rationale")
    exact_int(policy["max_report_bytes"], 266240, "max_report_bytes")
    return policy


def load_report(path, max_bytes, label):
    data = path.read_bytes()
    require(len(data) <= max_bytes, f"{label}: report exceeds byte budget")
    report = json.loads(data.decode("utf-8"), parse_constant=reject_constant)
    require(type(report) is dict, f"{label}: report must be a JSON object")
    return report


def reject_constant(value):
    raise ValueError(f"non-finite JSON constant {value}")


def section_of(report, side, name, label):
    parent = report.get(side)
    require(type(parent) is dict, f"{label}: missing {side} section")
    section = parent.get(name)
    require(type(section) is dict, f"{label}: missing {side} {name} section")
    return section


def timing_map(section, label):
    records = section.get("timings")
    require(type(records) is list and records
            and all(type(item) is dict for item in records),
            f"{label}: invalid timing records")
    result = {}
    for record in records:
        operation = record.get("operation")
        require(type(operation) is str and operation not in result,
                f"{label}: duplicate or invalid timing operation")
        result[operation] = record
    return result


def is_unknown_token(value):
    return type(value) is str and value.strip().casefold() in UNKNOWN_TOKENS


def reject_unknown_verdicts(node, label):
    """Fail closed on report-only verdicts and unknown runtime markers.

    The producer never emits status/verdict/result keys and never reports an
    unknown runtime. A report carrying such a key (unless explicitly passed)
    or an unknown/unavailable marker stays unknown and must not satisfy the
    release gate.
    """
    if type(node) is dict:
        for key, value in node.items():
            if key in FORBIDDEN_VERDICT_KEYS and value != "passed":
                raise ValueError(f"{label}: {key} is not passed")
            if is_unknown_token(value):
                raise ValueError(f"{label}: unknown runtime marker under {key!r}")
            reject_unknown_verdicts(value, label)
    elif type(node) is list:
        for value in node:
            reject_unknown_verdicts(value, label)
    elif is_unknown_token(node):
        raise ValueError(f"{label}: unknown runtime marker")


def check_known_runtime(identity, side, name, label):
    for key in ("rustc", "target_arch", "runner_name", "runner_arch", "cpu_model"):
        value = identity.get(key)
        require(type(value) is str and value.strip()
                and not is_unknown_token(value),
                f"{label}: {side} {name} unknown runtime {key}")
    parallelism = identity.get("available_parallelism")
    require(type(parallelism) is int and not isinstance(parallelism, bool)
            and parallelism > 0,
            f"{label}: {side} {name} unknown available_parallelism")


def check_identities(report, policy, platform, expected, label, run_ids, product_profile):
    spec = policy["platform_identity"][platform]
    required_features = policy["required_features"]
    for side, revision in (("baseline", policy["baseline_sha"]),
                           ("candidate", expected)):
        for name in ("corpus", "j2k"):
            section = section_of(report, side, name, label)
            correctness = section.get("correctness")
            require(type(correctness) is dict, f"{label}: invalid {side} {name} correctness")
            timings = section.get("timings")
            require(type(timings) is list and timings
                    and all(type(item) is dict for item in timings),
                    f"{label}: invalid {side} {name} timings")
            for record in [correctness, *timings]:
                require(type(record) is dict, f"{label}: invalid {side} {name} identity record")
                identity = record.get("identity")
                require(type(identity) is dict, f"{label}: invalid {side} {name} identity")
                require(identity.get("identity_schema") == IDENTITY_SCHEMA,
                        f"{label}: {side} {name} identity schema mismatch")
                require(identity.get("features") == required_features,
                        f"{label}: {side} {name} default features are not enabled")
                profile, level = identity.get("build_profile"), identity.get("release_opt_level")
                require(profile in ("debug", "release"),
                        f"{label}: {side} {name} invalid build profile")
                require((profile == "debug" and level is None)
                        or (profile == "release" and type(level) is str
                            and level in ("0", "1", "2", "3", "s", "z")),
                        f"{label}: {side} {name} invalid release_opt_level")
                require(profile == product_profile["build_profile"]
                        and level == product_profile["release_opt_level"],
                        f"{label}: {side} {name} wrong product build profile")
                require(identity.get("source_revision") == revision,
                        f"{label}: {side} {name} source_revision mismatch")
                require(identity.get("target_os") == spec["target_os"]
                        and identity.get("runner_os") == spec["runner_os"],
                        f"{label}: {side} {name} platform identity mismatch")
                check_known_runtime(identity, side, name, label)
                run_id = identity.get("workflow_run_id")
                require(type(run_id) is str and run_id.strip(),
                        f"{label}: {side} {name} missing workflow_run_id")
                run_ids.add(run_id)


def check_pdfium_attribution(report, platform, label):
    """Non-macOS corpus timings must name the exact verified staged library."""
    if platform == "macos":
        return
    filename = {"linux": "libpdfium.so", "windows": "pdfium.dll"}[platform]
    for side in ("baseline", "candidate"):
        runtime = section_of(report, side, "corpus", label).get("pdfium_runtime")
        require(type(runtime) is dict and type(runtime.get("path")) is str
                and runtime["path"].strip(),
                f"{label}: {side} corpus has no loaded PDFium library attribution")
        require(runtime.get("required") is True,
                f"{label}: {side} corpus did not require the staged PDFium library")
        parent, name = report_path_parts(runtime["path"], platform)
        require(name == filename,
                f"{label}: {side} corpus loaded an unexpected PDFium filename")
        side_report = report.get(side)
        worktree = side_report.get("worktree") if type(side_report) is dict else None
        require(type(worktree) is str and worktree.strip(),
                f"{label}: {side} worktree identity is missing")
        require(parent == report_path(worktree, platform),
                f"{label}: {side} corpus PDFium path is not the staged worktree library")


def check_pinned_ffmpeg_runtime(report, platform, label, pinned):
    """FFmpeg-bearing corpus records must report the pinned bundled runtime.

    A system runtime can agree with itself on both sides of a pair, so strict
    pairing alone is not enough: the recorded ABI, configure flags and license
    must also match the FFmpeg pin used by the production packages. POSIX builds
    use one upstream configure recipe; Windows uses the pinned vcpkg port and is
    checked against its invariant MSVC/LGPL flags.
    """
    for side in ('baseline', 'candidate'):
        corpus = section_of(report, side, 'corpus', label)
        correctness = corpus.get('correctness')
        require(type(correctness) is dict, f'{label}: invalid {side} corpus correctness')
        records = [correctness, *(record for record in corpus['timings']
                                 if record.get('uses_ffmpeg') is True)]
        for record in records:
            identity = record.get('identity')
            runtime = identity.get('ffmpeg_runtime') if type(identity) is dict else None
            require(type(runtime) is dict, f'{label}: {side} corpus has no FFmpeg runtime identity')
            version = runtime.get('codec_version')
            require(type(version) is int and version == pinned['codec_version'],
                    f'{label}: {side} pinned FFmpeg codec_version mismatch')
            try:
                flags = shlex.split(ffmpeg_configuration(runtime.get('configuration')))
            except ValueError as error:
                raise ValueError(f'{label}: {side} {error}') from error
            if platform == 'windows':
                missing = [flag for flag in WINDOWS_FFMPEG_REQUIRED_FLAGS if flag not in flags]
                forbidden = [flag for flag in WINDOWS_FFMPEG_FORBIDDEN_FLAGS if flag in flags]
                require(not missing and not forbidden,
                        f'{label}: {side} pinned vcpkg FFmpeg flags mismatch')
            else:
                require(' '.join(flags) == pinned['configuration'],
                        f'{label}: {side} pinned FFmpeg configuration mismatch')
            require(runtime.get('license') == pinned['license'],
                    f'{label}: {side} pinned FFmpeg license mismatch')


def check_pairs(pairs, maps, section_name, policy, label):
    require(type(pairs) is list and pairs and all(type(pair) is dict for pair in pairs),
            f"{label}: missing {section_name} pairs")
    t_critical = policy["t_critical_df7"]
    inconclusive = []
    for pair in pairs:
        operation = pair.get("operation")
        require(type(operation) is str
                and all(operation in maps[section_name][side] for side in ("baseline", "candidate")),
                f"{label}: {section_name} pair has no source timing for {operation}")
        require("paired_differences_ns" not in pair and "positive_differences" not in pair,
                f"{label}: {section_name} {operation} stale sign-test fields present")
        baseline = pair.get("baseline_median_ns")
        candidate = pair.get("candidate_median_ns")
        delta = pair.get("candidate_minus_baseline_ns")
        require(type(baseline) is int and baseline > 0,
                f"{label}: {section_name} {operation} invalid baseline median")
        require(type(candidate) is int and candidate >= 0,
                f"{label}: {section_name} {operation} invalid candidate median")
        require(type(delta) is int and delta == candidate - baseline,
                f"{label}: {section_name} {operation} median delta mismatch")
        medians = {}
        for side, median in (("baseline", baseline), ("candidate", candidate)):
            record = maps[section_name][side][operation]
            timing = record.get("timing") if type(record) is dict else None
            require(type(timing) is dict, f"{label}: {side} {operation} missing timing")
            require(timing.get("unit") == "nanoseconds",
                    f"{label}: {side} {operation} timing unit mismatch")
            require(type(timing.get("warmup_iterations")) is int
                    and timing["warmup_iterations"] == policy["warmups"],
                    f"{label}: {side} {operation} warmup count mismatch")
            require(type(timing.get("sample_count")) is int
                    and timing["sample_count"] == policy["samples"],
                    f"{label}: {side} {operation} sample count mismatch")
            require(type(timing.get("rounds")) is int
                    and timing["rounds"] == policy["rounds"],
                    f"{label}: {side} {operation} round count mismatch")
            values = timing.get("samples_ns")
            require(type(values) is list and len(values) == policy["samples"]
                    and all(type(value) is int and value >= 0 for value in values),
                    f"{label}: {side} {operation} invalid chronological samples")
            blocks = timing.get("round_medians_ns")
            require(type(blocks) is list and len(blocks) == policy["rounds"]
                    and all(type(value) is int and value >= 0 for value in blocks),
                    f"{label}: {side} {operation} invalid round medians")
            require(policy["samples"] % policy["rounds"] == 0,
                    f"{label}: {side} {operation} invalid paired sample budget")
            block = policy["samples"] // policy["rounds"]
            for index in range(policy["rounds"]):
                chunk = values[index * block:(index + 1) * block]
                require(len(chunk) == block,
                        f"{label}: {side} {operation} invalid round block size")
                require(blocks[index] == percentile(sorted(chunk), 50),
                        f"{label}: {side} {operation} round median mismatch")
            for key, value in timing_statistics(values, f"{label}: {side} {operation}").items():
                require(timing.get(key) == value,
                        f"{label}: {side} {operation} recomputed {key} mismatch")
            require(timing.get("median") == median,
                    f"{label}: {side} {operation} paired median does not match source")
            medians[side] = blocks
        expected_deltas = [candidate - baseline
                           for baseline, candidate in zip(medians["baseline"],
                                                          medians["candidate"])]
        require(pair.get("round_deltas_ns") == expected_deltas,
                f"{label}: {section_name} {operation} round deltas mismatch")
        expected_balanced = [expected_deltas[index] + expected_deltas[index + 1]
                             for index in range(0, len(expected_deltas), 2)]
        require(pair.get("balanced_delta_sums_ns") == expected_balanced,
                f"{label}: {section_name} {operation} balanced sums mismatch")
        balanced = pair.get("balanced_delta_sums_ns")
        require(type(balanced) is list and len(balanced) == policy["rounds"] // 2
                and balanced == expected_balanced
                and all(type(value) is int for value in balanced),
                f"{label}: {section_name} {operation} invalid balanced sums")
        effect, lower, upper, deviation = _balanced_bounds_ns(balanced, t_critical)
        margin = policy["min_relative_effect"] * baseline
        require(not lower > margin,
                f"{label}: {section_name} {operation} demonstrated slowdown: "
                f"lower bound {lower:.3f}ns exceeds margin {margin:.3f}ns "
                f"(effect {effect:.3f}ns, sd {deviation:.3f}ns, "
                f"t_critical {t_critical:.3f})")
        if upper > margin:
            inconclusive.append(dict(section=section_name, operation=operation,
                                     effect_ns=effect, lower_bound_ns=lower,
                                     upper_bound_ns=upper, margin_ns=margin,
                                     sd_ns=deviation))
    return inconclusive


def validate_report(report, path, platform, expected, harness_digests, build_script_digest,
                   policy, run_ids, pinned, product_profile):
    label = f"{platform} report {path}"
    reject_unknown_verdicts(report, label)
    require(report.get("schema") == REPORT_SCHEMA, f"{label}: unexpected schema")
    require(report.get("parity_claim") == PARITY_CLAIM, f"{label}: unexpected parity_claim")
    require(report.get("diagnostic_control") is None,
            f"{label}: diagnostic control report is not gate evidence")
    require(report.get("gate_eligible", True) is True,
            f"{label}: report marked not gate eligible")
    require(report.get("harness_revision") is None,
            f"{label}: harness-override report is not gate evidence")
    require(report.get("measurement_rounds") == measurement_rounds(),
            f"{label}: measurement round alternation mismatch")
    revision = report.get("source_revision")
    require(type(revision) is dict and set(revision) == {"baseline", "candidate"},
            f"{label}: invalid source_revision")
    require(revision["baseline"] == policy["baseline_sha"]
            and revision["candidate"] == expected, f"{label}: source revision mismatch")
    pin = report.get("fixture_pin")
    require(type(pin) is dict and set(pin) == {"filename", "sha256", "size_bytes"}
            and pin["filename"] == FIXTURE and pin["sha256"] == FIXTURE_SHA256
            and pin["size_bytes"] == FIXTURE_SIZE, f"{label}: fixture pin mismatch")
    require(not set(HEVC_CONTROLS).intersection(report), f"{label}: diagnostic HEVC controls")
    for key, expected_digest in harness_digests.items():
        require(report.get(key) == expected_digest, f"{label}: {key} harness digest mismatch")
    require(report.get("build_script_sha256") == build_script_digest,
            f"{label}: build script digest mismatch")

    for side in ('baseline', 'candidate'):
        for name, operations in (('corpus', policy['required_operations']),
                                 ('j2k', (J2K_OPERATION,))):
            validate_exported_section(section_of(report, side, name, label), operations,
                                      f'{label}: {side} {name}')

    try:
        paired, paired_j2k, unpaired = pairing_plan(report.get("baseline"),
                                                    report.get("candidate"))
    except Exception as error:
        raise ValueError(f"{label}: pairing recomputation failed: {error}") from error
    require(report.get("paired_latency") == paired, f"{label}: paired_latency was tampered with")
    require(report.get("paired_j2k") == paired_j2k, f"{label}: paired_j2k was tampered with")
    require(report.get("unpaired") == unpaired, f"{label}: unpaired summary was tampered with")
    require(unpaired == [], f"{label}: unpaired sections are present")
    require(type(paired_j2k) is dict and paired_j2k.get("operation") == J2K_OPERATION,
            f"{label}: missing paired J2K timing")
    require(type(paired) is list and all(type(pair) is dict for pair in paired),
            f"{label}: invalid paired_latency")
    operations = [pair["operation"] for pair in paired]
    require(len(operations) == len(set(operations))
            and set(operations) == set(policy["required_operations"]),
            f"{label}: paired_latency operation set mismatch")

    check_identities(report, policy, platform, expected, label, run_ids, product_profile)
    check_pinned_ffmpeg_runtime(report, platform, label, pinned)
    check_pdfium_attribution(report, platform, label)
    for side in ('baseline', 'candidate'):
        corpus = report[side]['corpus']
        require(all(item['identity'] == corpus['correctness']['identity']
                    for item in corpus['timings']), f'{label}: {side} child identity mismatch')
    maps = {}
    for name in ("corpus", "j2k"):
        maps[name] = {}
        for side in ("baseline", "candidate"):
            maps[name][side] = timing_map(section_of(report, side, name, label),
                                          f"{label}: {side} {name}")
    inconclusive = []
    for outcomes in (check_pairs(paired, maps, "corpus", policy, label),
                     check_pairs([paired_j2k], maps, "j2k", policy, label)):
        for outcome in outcomes:
            outcome = dict(outcome, label=label)
            inconclusive.append(outcome)
    return inconclusive


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", type=Path, default=ROOT)
    parser.add_argument("--expected-sha", required=True)
    parser.add_argument("--policy", type=Path, default=ROOT / "scripts" / "release-parity.json")
    parser.add_argument("reports", nargs=3, metavar=("linux-report", "macos-report", "windows-report"))
    args = parser.parse_args()
    try:
        require(args.repo.is_dir(), "repo directory is required")
        require(SHA_PATTERN.fullmatch(args.expected_sha) is not None,
                "expected SHA must be a full commit SHA")
        policy = load_policy(args.policy)
        product_profiles = load_product_profiles(
            ROOT / "scripts" / "product-build-profile.json")
        pinned = pinned_ffmpeg_identity()
        harness_digests = {
            key: digest(args.repo / EXAMPLES / name)
            for key, name in (("harness_sha256", HARNESS), ("corpus_harness_sha256", CORPUS_HARNESS))
        }
        build_script_path = args.repo / BUILD_SCRIPT
        require(build_script_path.is_file(), "repo has no preview build script")
        build_script_digest = digest(build_script_path)
        run_ids = set()
        inconclusive = []
        for platform, path in zip(PLATFORMS, args.reports):
            report = load_report(Path(path), policy["max_report_bytes"], platform)
            inconclusive.extend(validate_report(
                report, path, platform, args.expected_sha, harness_digests,
                build_script_digest, policy, run_ids, pinned,
                product_profiles[platform]))
        require(len(run_ids) == 1, "reports come from different workflow runs")
    except Exception as error:
        parser.exit(1, f"release parity verification failed: {error}\n")
    for outcome in inconclusive:
        print(f"inconclusive timing (equivalence not demonstrated, no demonstrated slowdown): "
              f"{outcome['label']} {outcome['section']} {outcome['operation']}: "
              f"effect {outcome['effect_ns']:.3f}ns lower {outcome['lower_bound_ns']:.3f}ns "
              f"upper {outcome['upper_bound_ns']:.3f}ns margin {outcome['margin_ns']:.3f}ns "
              f"sd {outcome['sd_ns']:.3f}ns")
    if inconclusive:
        print(f"release parity evidence accepted with inconclusive timing on "
              f"{len(inconclusive)} operation(s): equivalence NOT demonstrated; "
              f"no demonstrated slowdown")
    else:
        print("release parity evidence accepted for linux, macos and windows")


if __name__ == "__main__":
    main()
