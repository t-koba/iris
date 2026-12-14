#!/usr/bin/env python3
"""Bounded offline tests for the single-report release-policy verdict driver."""
import json
import subprocess
import sys
import tempfile
import unittest
from importlib.util import module_from_spec, spec_from_file_location
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "scripts"))


def load(name, path):
    spec = spec_from_file_location(name, path)
    module = module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


fixtures = load("release_policy_report_fixtures", ROOT / "scripts" / "test-release-policy.py")
driver = load("release_policy_report", ROOT / "scripts" / "release-policy-report.py")

PDFIUM_BLOCKER = "Linux PDFium: verified provenance-check attestation required"


def write_report(directory, name, value):
    path = Path(directory) / name
    path.write_text(json.dumps(value), encoding="utf-8")
    return path


def denied_linux_report():
    """Synthetic Linux closure denied only by the release-only PDFium hold."""
    value = fixtures.complete_report("linux")
    for row in value["records"]:
        if row.get("kind") == "provenance-check" and row.get("subject") == "PDFium":
            row["attestation_verified"] = False
    errors = fixtures.module.validate(value, fixtures.POLICY, fixtures.WORKSPACE)
    assert errors == [PDFIUM_BLOCKER], errors
    return value


def run_driver(*argv):
    return subprocess.run([sys.executable, str(ROOT / "scripts" / "release-policy-report.py"),
                           *argv], capture_output=True, text=True, timeout=60)


def read_verdict(path):
    return json.loads(Path(path).read_text(encoding="utf-8"))


class Report(unittest.TestCase):
    def test_clean_macos_report_passes_without_expected_blockers(self):
        value = fixtures.complete_report("macos")
        self.assertEqual(fixtures.module.validate(value, fixtures.POLICY, fixtures.WORKSPACE), [])
        with tempfile.TemporaryDirectory() as directory:
            report = write_report(directory, "macos-product.json", value)
            verdict_path = Path(directory) / "audit" / "release-policy-macos.json"
            result = run_driver(str(report), "--output", str(verdict_path))
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            verdict = read_verdict(verdict_path)
            self.assertEqual(verdict, {"platform": "macos", "status": "pass",
                                       "errors": [], "expected_blockers": []})

    def test_pdfium_only_denial_is_expected_not_a_pass(self):
        with tempfile.TemporaryDirectory() as directory:
            report = write_report(directory, "linux-native-closure.json", denied_linux_report())
            verdict_path = Path(directory) / "audit" / "release-policy-linux.json"
            result = run_driver(str(report), "--output", str(verdict_path),
                                "--expect-blocker", PDFIUM_BLOCKER)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            verdict = read_verdict(verdict_path)
            self.assertEqual(verdict["platform"], "linux")
            self.assertEqual(verdict["status"], "denied_expected")
            self.assertEqual(verdict["errors"], [PDFIUM_BLOCKER])
            self.assertEqual(verdict["expected_blockers"], [PDFIUM_BLOCKER])

    def test_unexpected_blocker_fails_closed_with_verdict(self):
        with tempfile.TemporaryDirectory() as directory:
            report = write_report(directory, "linux-native-closure.json", denied_linux_report())
            # No expected blocker: the same denial is unexpected and must fail.
            verdict_path = Path(directory) / "unexpected.json"
            result = run_driver(str(report), "--output", str(verdict_path))
            self.assertNotEqual(result.returncode, 0)
            verdict = read_verdict(verdict_path)
            self.assertEqual(verdict["status"], "denied_unexpected")
            self.assertEqual(verdict["errors"], [PDFIUM_BLOCKER])
            # An expected blocker that matches nothing does not excuse a denial.
            other_path = Path(directory) / "other.json"
            result = run_driver(str(report), "--output", str(other_path),
                                "--expect-blocker", "no such error")
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(read_verdict(other_path)["status"], "denied_unexpected")
            # An extra denial beyond the expected one is still unexpected.
            extra = denied_linux_report()
            probe = next(row for row in extra["records"]
                         if row["kind"] == "command" and "probe-library" in row["argv"])
            probe["status"] = 1
            extra_errors = fixtures.module.validate(
                extra, fixtures.POLICY, fixtures.WORKSPACE)
            self.assertIn(PDFIUM_BLOCKER, extra_errors)
            self.assertGreater(len(extra_errors), 1, extra_errors)
            extra_report = write_report(directory, "extra.json", extra)
            extra_path = Path(directory) / "extra-verdict.json"
            result = run_driver(str(extra_report), "--output", str(extra_path),
                                "--expect-blocker", PDFIUM_BLOCKER)
            self.assertNotEqual(result.returncode, 0)
            verdict = read_verdict(extra_path)
            self.assertEqual(verdict["status"], "denied_unexpected")
            self.assertEqual(verdict["expected_blockers"], [PDFIUM_BLOCKER])

    def test_malformed_report_and_policy_fail_closed_without_verdict(self):
        cases = {
            "truncated.json": '{"schema": 1,',
            "duplicate-key.json": '{"schema": 1, "schema": 1}',
            "wrong-type.json": "[]",
        }
        with tempfile.TemporaryDirectory() as directory:
            for name, content in cases.items():
                with self.subTest(case=name):
                    report = Path(directory) / name
                    report.write_text(content, encoding="utf-8")
                    verdict_path = Path(directory) / (name + ".verdict.json")
                    result = run_driver(str(report), "--output", str(verdict_path))
                    self.assertNotEqual(result.returncode, 0, result.stdout)
                    self.assertFalse(verdict_path.exists())
            with self.subTest(case="missing-report"):
                verdict_path = Path(directory) / "missing-verdict.json"
                result = run_driver(str(Path(directory) / "absent.json"),
                                    "--output", str(verdict_path))
                self.assertNotEqual(result.returncode, 0)
                self.assertFalse(verdict_path.exists())
            with self.subTest(case="byte-bound"):
                report = write_report(directory, "macos.json", fixtures.complete_report("macos"))
                verdict_path = Path(directory) / "bound-verdict.json"
                result = run_driver(str(report), "--output", str(verdict_path),
                                    "--max-report-bytes", "16")
                self.assertNotEqual(result.returncode, 0)
                self.assertFalse(verdict_path.exists())
            with self.subTest(case="malformed-policy"):
                report = write_report(directory, "macos.json", fixtures.complete_report("macos"))
                policy = Path(directory) / "policy.json"
                policy.write_text('{"schema": 1,', encoding="utf-8")
                verdict_path = Path(directory) / "policy-verdict.json"
                result = run_driver(str(report), "--output", str(verdict_path),
                                    "--policy", str(policy))
                self.assertNotEqual(result.returncode, 0)
                self.assertFalse(verdict_path.exists())

    def test_driver_reuses_the_tag_gate_policy_check(self):
        source = (ROOT / "scripts" / "release-policy-report.py").read_text(encoding="utf-8")
        self.assertIn("release_policy.validate(", source)
        self.assertIn("release_policy.load_policy(", source)
        self.assertIn("release_policy.workspace_packages()", source)
        self.assertIn("IRIS_RELEASE_AUDIT_MAX_REPORT_BYTES", source)
        self.assertIn("IRIS_RELEASE_POLICY_MAX_BYTES", source)
        # The driver must not reimplement policy checks it delegates.
        for token in ("forbidden_ffmpeg_flags", "ffmpeg_components", "allowed_licenses",
                      "attestation_verified", "native-closure"):
            self.assertNotIn(token, source)

    def test_help_documents_the_expected_blocker_option(self):
        result = subprocess.run([sys.executable, str(ROOT / "scripts" / "release-policy-report.py"),
                                 "--help"], capture_output=True, text=True, timeout=60)
        self.assertEqual(result.returncode, 0)
        self.assertIn("--expect-blocker", result.stdout)
        self.assertIn("--output", result.stdout)


if __name__ == "__main__":
    unittest.main()
