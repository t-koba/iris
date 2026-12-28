#!/usr/bin/env python3
"""Offline contracts for first-release notes and installation warnings."""
import os
from pathlib import Path
import re
import subprocess
import tempfile
import textwrap
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
WORKFLOW = ROOT / ".github/workflows/release.yml"


def step(workflow, name):
    return re.split(r"\n(?:      - |  [\w-]+:\n)",
                    workflow.split(f"      - name: {name}\n", 1)[1], maxsplit=1)[0]


def release_notes_source(root=ROOT):
    path = root / "RELEASE_NOTES.md"
    if path.is_file():
        notes = path.read_text(encoding="utf-8")
    else:
        sha = os.environ.get("GITHUB_SHA")
        if not sha:
            raise AssertionError("release notes are missing from the source tree")
        result = subprocess.run(
            ["git", "show", f"{sha}^:RELEASE_NOTES.md"], cwd=root,
            capture_output=True, text=True, encoding="utf-8")
        if result.returncode:
            raise AssertionError("release notes are missing from the tagged commit's first parent")
        notes = result.stdout
    if not notes.strip():
        raise AssertionError("release notes are empty")
    return notes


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
        english = (
            "Iris is a cross-platform file manager",
            "macOS 14+ on Apple Silicon", "Linux x86_64", "Windows x64",
            "Search folders by name, file details, GPS area, or PDF text",
            "PDF search does not perform OCR",
            "Online-only files are not downloaded for automatic previews",
            "Canceling leaves completed files in place",
            "check both locations before retrying an interrupted move",
            "Windows mapped-share moves use **Jobs → View Move records**",
            "With an SSH mapping configured for a mounted SMB/NFS share",
            "copies and moves can use SFTP in either direction",
            "both paths refer to the same files and changes are visible both ways",
            "Direct SFTP connections are read-only",
            "System appearance follows the desktop light or dark theme",
            "Native screen-reader support is not available yet",
            "Back up irreplaceable files",
        )
        japanese = (
            "Iris の最初の公開リリースです",
            "macOS 14 以降の Apple Silicon、Linux x86_64、Windows x64",
            "PDF の OCR は行いません",
            "オンライン専用ファイルは自動プレビューのためにダウンロードしません",
            "キャンセルしても完了済みのファイルは残ります",
            "Windows の共有移動ではローカルの原本を「ジョブ」→「移動記録を表示」",
            "マウントした SMB/NFS 共有に SSH マッピングを設定すると",
            "通常ファイルのコピーや移動を双方向で SFTP 経由にできます",
            "両方のパスが同じファイルを指し、変更が双方向に反映される場合だけ有効にしてください",
            "SFTP への直接接続は読み取り専用",
            "Linux の「システム」外観はデスクトップのライト／ダーク設定に追従します",
            "ネイティブのスクリーンリーダーにはまだ対応していません",
            "重要なファイルはバックアップし",
        )
        for marker in (*english, *japanese):
            with self.subTest(marker=marker):
                self.assertIn(marker, notes)
        self.assertIn("## 日本語\n\nIris は", notes)

    def test_complete_release_body_is_repeatable_and_keeps_both_sections(self):
        warning = step(self.text, "Write unsigned-release warning")
        assemble = step(self.text, "Assemble complete release description")
        publish = step(self.text, "Publish complete release")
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

            git("init", "-q", "--initial-branch=dev")
            git("config", "user.name", "Release notes test")
            git("config", "user.email", "release-notes-test@example.invalid")
            notes = release_notes_source()
            (repo / "RELEASE_NOTES.md").write_text(notes, encoding="utf-8")
            (repo / "version.txt").write_text("0.3.0\n", encoding="utf-8")
            git("add", "RELEASE_NOTES.md", "version.txt")
            git("commit", "-m", "Prepare development release notes")
            released_dev_head = subprocess.run(
                ["git", "rev-parse", "HEAD"], cwd=repo, check=True,
                capture_output=True, text=True).stdout.strip()
            (repo / "version.txt").write_text("0.4.0\n", encoding="utf-8")
            git("rm", "RELEASE_NOTES.md")
            git("add", "version.txt")
            git("commit", "-m", "Raise version and remove release notes")
            sha = subprocess.run(["git", "rev-parse", "HEAD"], cwd=repo, check=True,
                                 capture_output=True, text=True).stdout.strip()
            parents = subprocess.run(
                ["git", "rev-list", "--parents", "-n", "1", sha], cwd=repo, check=True,
                capture_output=True, text=True).stdout.split()
            self.assertEqual(parents, [sha, released_dev_head])
            self.assertFalse((repo / "RELEASE_NOTES.md").exists())
            first_parent = subprocess.run(
                ["git", "show", f"{sha}^:RELEASE_NOTES.md"], cwd=repo, check=True,
                capture_output=True, text=True, encoding="utf-8").stdout
            self.assertEqual(first_parent, notes)
            with patch.dict(os.environ, {"GITHUB_SHA": sha}):
                self.assertEqual(release_notes_source(repo), notes)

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

            parent_env = {**env, "GITHUB_SHA": released_dev_head}
            result = run_step(assemble, repo, **parent_env)
            self.assertEqual(result.returncode, 0, result.stderr)
            source_body = (runner_temp / "iris-release-description.md").read_text(
                encoding="utf-8")
            result = run_step(assemble, repo, **env)
            self.assertEqual(result.returncode, 0, result.stderr)
            first = (runner_temp / "iris-release-description.md").read_text(encoding="utf-8")
            self.assertEqual(source_body, first)
            result = run_step(assemble, repo, **env)
            self.assertEqual(result.returncode, 0, result.stderr)
            second = (runner_temp / "iris-release-description.md").read_text(encoding="utf-8")
            self.assertEqual(first, second)
            self.assertTrue(first.startswith(notes.rstrip()))
            self.assertEqual(first.count("## Unsigned release and OS warnings"), 1)
            self.assertIn("Native screen-reader support is not available yet", first)
            self.assertIn("SHA-256 files verify byte equality only", first)
            self.assertIn("Read the [English installation guide]", first)

    def test_release_notes_validation_fails_without_first_parent_notes(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)

            def git(*args):
                subprocess.run(["git", *args], cwd=repo, check=True,
                               capture_output=True, text=True)

            git("init", "-q", "--initial-branch=dev")
            git("config", "user.name", "Release notes test")
            git("config", "user.email", "release-notes-test@example.invalid")
            (repo / "version.txt").write_text("0.3.0\n", encoding="utf-8")
            git("add", "version.txt")
            git("commit", "-m", "Create development head")
            (repo / "version.txt").write_text("0.4.0\n", encoding="utf-8")
            git("commit", "-am", "Raise version without release notes")
            sha = subprocess.run(
                ["git", "rev-parse", "HEAD"], cwd=repo, check=True,
                capture_output=True, text=True).stdout.strip()
            with patch.dict(os.environ, {"GITHUB_SHA": sha}):
                with self.assertRaises(AssertionError):
                    release_notes_source(repo)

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
