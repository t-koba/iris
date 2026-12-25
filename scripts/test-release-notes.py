#!/usr/bin/env python3
"""Offline contracts for first-release notes and installation warnings."""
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


def release_notes_source(root=ROOT):
    path = root / "RELEASE_NOTES.md"
    if path.is_file():
        return path.read_text(encoding="utf-8")
    result = subprocess.run(["git", "show", "HEAD^:RELEASE_NOTES.md"], cwd=root,
                            capture_output=True, text=True, encoding="utf-8")
    if result.returncode:
        raise AssertionError("release notes are missing from the release commit and its parent")
    return result.stdout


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

    def test_first_release_notes_answer_new_user_questions(self):
        notes = release_notes_source()
        for marker in (
            "Iris is a cross-platform file manager",
            "Iris's first public release",
            "macOS 14 or later", "Apple Silicon (arm64) only",
            "Ubuntu 24.04 LTS x86_64", "Windows x64",
            "Release-package startup checks passed on Ubuntu 24.04 LTS (x86_64)",
            "macOS 26.7.3 (Apple Silicon/arm64)", "Windows Server 2025 (x64)",
            "the general CI suite also ran on Ubuntu 26.04 LTS",
            "macOS 14.0 is the minimum deployment target for this build",
            "Iris-macos.zip", "Iris-linux-appdir.tar.gz", "Iris-windows-setup.exe",
            "Native screen-reader support is not available yet",
            "Keep backups of irreplaceable data",
            "macOS 14 以降、Apple Silicon（arm64）のみ",
            "リリース用パッケージの起動チェックは Ubuntu 24.04 LTS（x86_64）",
            "macOS 26.7.3（Apple Silicon／arm64）", "Windows Server 2025（x64）で成功しました",
            "通常の CI テストは Ubuntu 26.04 LTS でも実行しました",
            "macOS 14.0 はこのビルドの最低デプロイメント対象",
            "macOS 14 自体では直接実行確認していません",
            "初めての公開リリースです", "ネイティブのスクリーンリーダー対応はまだありません",
            "重要なデータはバックアップ", "Iris-windows-setup.exe",
        ):
            with self.subTest(marker=marker):
                self.assertIn(marker, notes)

    def test_complete_release_body_is_repeatable_and_keeps_both_sections(self):
        warning = step(self.text, "Write unsigned-release warning")
        assemble = step(self.text, "Assemble complete release description")
        publish = step(self.text, "Publish complete release")
        self.assertIn('git show "${GITHUB_SHA}^:RELEASE_NOTES.md"', assemble)
        self.assertIn("iris-unsigned-warning.md", assemble)
        self.assertIn("name: Iris ${{ github.ref_name }} (unsigned)", publish)
        self.assertIn("fail_on_unmatched_files: true", publish)
        self.assertIn("files: dist/release/*", publish)
        self.assertIn("body_path: ${{ runner.temp }}/iris-release-description.md", publish)
        self.assertNotIn("generate_release_notes: true", publish)
        self.assertNotIn("append_body:", publish)

        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            runner_temp = Path(tmp) / "runner"
            repo.mkdir()
            runner_temp.mkdir()

            def git(*args):
                subprocess.run(["git", *args], cwd=repo, check=True,
                               capture_output=True, text=True)

            git("init", "-q")
            git("config", "user.name", "Release notes test")
            git("config", "user.email", "release-notes-test@example.invalid")
            notes = release_notes_source()
            (repo / "RELEASE_NOTES.md").write_text(notes, encoding="utf-8")
            git("add", "RELEASE_NOTES.md")
            git("commit", "-m", "Add release notes")
            (repo / "RELEASE_NOTES.md").unlink()
            (repo / "release-commit").write_text("release commit\n", encoding="utf-8")
            git("add", "-A")
            git("commit", "-m", "Remove release notes from tagged commit")
            sha = subprocess.run(["git", "rev-parse", "HEAD"], cwd=repo, check=True,
                                 capture_output=True, text=True).stdout.strip()

            env = {
                "GITHUB_SHA": sha,
                "RUNNER_TEMP": str(runner_temp),
                "GITHUB_SERVER_URL": "https://github.com",
                "GITHUB_REPOSITORY": "example/iris",
                "GITHUB_REF_NAME": "v0.4.0",
            }
            result = run_step(warning, repo, **env)
            self.assertEqual(result.returncode, 0, result.stderr)
            warning_body = (runner_temp / "iris-unsigned-warning.md").read_text(encoding="utf-8")
            for marker in (
                "Unsigned release", "not notarized", "ad-hoc signature", "Gatekeeper",
                "Open Anyway", "SmartScreen", "Windows protected your PC", "Smart App Control",
                "do not disable", "docs/release.md", "docs/release-ja.md",
            ):
                with self.subTest(marker=marker):
                    self.assertIn(marker, warning_body)

            result = run_step(assemble, repo, **env)
            self.assertEqual(result.returncode, 0, result.stderr)
            first = (runner_temp / "iris-release-description.md").read_text(encoding="utf-8")
            result = run_step(assemble, repo, **env)
            self.assertEqual(result.returncode, 0, result.stderr)
            second = (runner_temp / "iris-release-description.md").read_text(encoding="utf-8")
            self.assertEqual(first, second)
            self.assertTrue(first.startswith(notes.rstrip()))
            self.assertEqual(first.count("## Unsigned release and OS warnings"), 1)
            self.assertIn("Native screen-reader support is not available yet", first)
            self.assertIn("SHA-256 files verify byte equality only", first)
            self.assertIn("Read the [English installation guide]", first)

    def test_installation_guides_document_exact_warning_examples_and_safe_paths(self):
        english = (ROOT / "docs/release.md").read_text(encoding="utf-8")
        japanese = (ROOT / "docs/release-ja.md").read_text(encoding="utf-8")
        for text, markers in (
            (english, (
                "cannot be opened because the developer cannot be verified",
                "cannot be opened because Apple cannot check it for malicious software",
                "Open Anyway", "Apple Silicon (arm64) binary", "macOS 26.7.3 (Apple Silicon)",
                "Windows protected your PC", "More info",
                "Run anyway", "Smart App Control", "have not been observed",
                "Do not disable system-wide protections",
            )),
            (japanese, (
                "cannot be opened because the developer cannot be verified",
                "cannot be opened because Apple cannot check it for malicious software",
                "このまま開く（Open Anyway）", "Apple Silicon（arm64）版のみ",
                "macOS 26.7.3（Apple Silicon）", "Windows protected your PC",
                "More info", "Run anyway", "Smart App Control",
                "確認していません", "システム全体の保護を無効にしないでください",
            )),
        ):
            for marker in markers:
                with self.subTest(marker=marker):
                    self.assertIn(marker, text)


if __name__ == "__main__":
    unittest.main()
