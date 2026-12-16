#!/usr/bin/env python3
"""Offline contracts for unsigned release notes and installation guides."""
import os
from pathlib import Path
import re
import subprocess
import tempfile
import textwrap
import unittest

ROOT = Path(__file__).resolve().parents[1]
WORKFLOW = ROOT / ".github/workflows/release.yml"


def step(workflow, name):
    return re.split(r"\n(?:      - |  [\w-]+:\n)",
                    workflow.split(f"      - name: {name}\n", 1)[1], maxsplit=1)[0]


def run_step(step_text, cwd, **env):
    script = textwrap.dedent(step_text.split("        run: |\n", 1)[1])
    isolated = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                "HOME": str(cwd), "TMPDIR": str(cwd), "LC_ALL": "C", **env}
    return subprocess.run(["bash", "-eo", "pipefail", "-c", script], cwd=cwd,
                          env=isolated, capture_output=True, text=True)


class ReleaseNotes(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.text = WORKFLOW.read_text(encoding="utf-8")

    def test_unsigned_release_notes(self):
        notes = step(self.text, "Write release notes")
        publish = step(self.text, "Publish complete release")
        self.assertIn("name: Iris ${{ github.ref_name }} (unsigned)", publish)
        self.assertIn("body_path: ${{ runner.temp }}/iris-release-notes.md", publish)
        self.assertIn("fail_on_unmatched_files: true", publish)
        self.assertIn("files: dist/release/*", publish)
        with tempfile.TemporaryDirectory() as tmp:
            result = run_step(notes, tmp, RUNNER_TEMP=tmp, GITHUB_SERVER_URL="https://github.com",
                              GITHUB_REPOSITORY="example/iris", GITHUB_REF_NAME="v1.2.3")
            self.assertEqual(result.returncode, 0, result.stderr)
            body = (Path(tmp) / "iris-release-notes.md").read_text(encoding="utf-8")
            for marker in ("Unsigned release", "not notarized", "ad-hoc signature", "Gatekeeper",
                           "Open Anyway", "SmartScreen", "Windows protected your PC", "Smart App Control",
                           "do not disable", "docs/release.md", "docs/release-ja.md"):
                self.assertIn(marker, body)

    def test_installation_guides_document_exact_warning_examples_and_safe_paths(self):
        english = (ROOT / "docs/release.md").read_text(encoding="utf-8")
        japanese = (ROOT / "docs/release-ja.md").read_text(encoding="utf-8")
        for text, markers in (
            (english, (
                "cannot be opened because the developer cannot be verified",
                "cannot be opened because Apple cannot check it for malicious software",
                "Open Anyway", "Windows protected your PC", "More info",
                "Run anyway", "Smart App Control", "have not been observed",
                "Do not disable system-wide protections",
            )),
            (japanese, (
                "cannot be opened because the developer cannot be verified",
                "cannot be opened because Apple cannot check it for malicious software",
                "このまま開く（Open Anyway）", "Windows protected your PC",
                "More info", "Run anyway", "Smart App Control",
                "確認していません", "システム全体の保護を無効にしないでください",
            )),
        ):
            for marker in markers:
                with self.subTest(marker=marker):
                    self.assertIn(marker, text)


if __name__ == "__main__":
    unittest.main()
