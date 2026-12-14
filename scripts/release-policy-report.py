#!/usr/bin/env python3
"""Validate one staged audit report against the release policy, report only.

Loads a single audit report with the same byte bound the tag-publication gate
uses, loads the release policy with the same bound, and runs the identical
``release_policy.validate()`` check. The verdict is retained as JSON evidence:
a clean report passes, a report denied only by explicitly expected blockers
(such as the release-only PDFium attestation absent from product CI) is kept
as an explicit expected denial, and anything else fails closed.

Policy check only; never legal/compliance approval or a package builder.
"""
import argparse
import importlib.util
import json
import os
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def load_release_policy():
    """Import the hyphenated gate module without reimplementing its checks."""
    spec = importlib.util.spec_from_file_location(
        "release_policy", ROOT / "scripts" / "release-policy.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


release_policy = load_release_policy()

sys.path.insert(0, str(ROOT / "scripts"))

from release_evidence import load_json  # noqa: E402


def parse_args(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("report", type=Path, help="single audit report JSON to validate")
    parser.add_argument("--output", type=Path, required=True,
                        help="verdict JSON to write (parent directories are created)")
    parser.add_argument("--policy", type=Path, default=ROOT / "scripts" / "release-policy.json",
                        help="release policy JSON (same default as the tag-publication gate)")
    parser.add_argument("--max-report-bytes", type=int,
                        default=os.environ.get("IRIS_RELEASE_AUDIT_MAX_REPORT_BYTES", "2097152"),
                        help="report byte bound (same default as the tag-publication gate)")
    parser.add_argument("--max-policy-bytes", type=int,
                        default=os.environ.get("IRIS_RELEASE_POLICY_MAX_BYTES", "65536"),
                        help="policy byte bound (same default as the tag-publication gate)")
    parser.add_argument("--expect-blocker", action="append", default=[],
                        help="error substring treated as an expected denial; repeatable, "
                             "comma-separated values are split; the denial is expected only "
                             "when every error matches and every blocker matches")
    args = parser.parse_args(argv)
    if min(args.max_report_bytes, args.max_policy_bytes) < 1:
        parser.error("byte limits must be positive")
    return args


def expected_blockers(groups):
    blockers = []
    for group in groups:
        blockers.extend(part.strip() for part in group.split(","))
    return [blocker for blocker in blockers if blocker]


def main():
    args = parse_args()
    expected = expected_blockers(args.expect_blocker)
    try:
        policy = release_policy.load_policy(args.policy, args.max_policy_bytes)
        report = load_json(args.report, args.max_report_bytes)
        workspace = release_policy.workspace_packages()
        errors = release_policy.validate(report, policy, workspace)
        platform = report["platform"]
    except (OSError, ValueError, TypeError, KeyError, RecursionError) as error:
        print(f"release-policy report {args.report}: invalid report or policy: {error}",
              file=sys.stderr)
        # Fail closed without a verdict: never retain a verdict for unreadable input.
        try:
            args.output.unlink()
        except OSError:
            pass
        return 2
    matched = [error for error in errors
               if any(blocker in error for blocker in expected)]
    covered = {blocker for blocker in expected
               if any(blocker in error for error in errors)}
    if not errors:
        status, expected_blockers_out = "pass", []
    elif expected and len(matched) == len(errors) and len(covered) == len(expected):
        status, expected_blockers_out = "denied_expected", list(errors)
    else:
        status, expected_blockers_out = "denied_unexpected", matched
    verdict = {"platform": platform, "status": status,
               "errors": list(errors), "expected_blockers": expected_blockers_out}
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(verdict, indent=2) + "\n", encoding="utf-8")
    print(f"policy check only \u2014 not legal/compliance approval: {args.report}: {status}")
    for error in errors:
        print("- " + error)
    return 0 if status in ("pass", "denied_expected") else 1


if __name__ == "__main__":
    sys.exit(main())
