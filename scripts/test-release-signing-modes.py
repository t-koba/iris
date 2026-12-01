#!/usr/bin/env python3
"""Offline contracts for the unsigned default and signed tag release."""
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import textwrap
import unittest

ROOT = Path(__file__).resolve().parents[1]
WORKFLOW = ROOT / ".github/workflows/release.yml"
SIGNED = "needs.release-preflight.outputs.signing_mode == 'signed'"


def step(workflow, name):
    return re.split(r"\n(?:      - |  [\w-]+:\n)",
                    workflow.split(f"      - name: {name}\n", 1)[1], maxsplit=1)[0]


def run_step(step_text, cwd, **env):
    script = textwrap.dedent(step_text.split("        run: |\n", 1)[1])
    isolated = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                "HOME": str(cwd), "TMPDIR": str(cwd), "LC_ALL": "C", **env}
    return subprocess.run(["bash", "-eo", "pipefail", "-c", script], cwd=cwd,
                          env=isolated, capture_output=True, text=True)


class ReleaseModes(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.text = WORKFLOW.read_text(encoding="utf-8")

    def test_signing_mode_resolves_before_packaging(self):
        resolve = step(self.text, "Resolve release signing mode")
        self.assertIn("id: signing", resolve)
        self.assertIn("IRIS_RELEASE_SIGNING_MODE: ${{ vars.IRIS_RELEASE_SIGNING_MODE }}", resolve)
        self.assertIn("signing_mode: ${{ steps.signing.outputs.mode }}", self.text)
        tag = "refs/tags/v1.2.3"
        with tempfile.TemporaryDirectory() as tmp:
            output = Path(tmp) / "output"
            for mode, event, ref, expected in (
                ("", "push", tag, "unsigned"),
                ("unsigned", "push", tag, "unsigned"),
                ("signed", "push", tag, "signed"),
                ("signed", "workflow_dispatch", tag, "unsigned"),
                ("signed", "push", "refs/heads/v1.2.3", "unsigned"),
                ("Signed", "push", tag, None),
                ("signed ", "push", tag, None),
                ("unknown", "workflow_dispatch", tag, None),
            ):
                with self.subTest(mode=mode, event=event, ref=ref):
                    output.unlink(missing_ok=True)
                    result = run_step(resolve, tmp, IRIS_RELEASE_SIGNING_MODE=mode,
                                      GITHUB_EVENT_NAME=event, GITHUB_REF=ref, GITHUB_OUTPUT=str(output))
                    if expected is None:
                        self.assertNotEqual(result.returncode, 0)
                        self.assertIn("must be unsigned or signed", result.stderr)
                        self.assertFalse(output.exists())
                    else:
                        self.assertEqual(result.returncode, 0, result.stderr)
                        self.assertEqual(output.read_text(), f"mode={expected}\n")

    def test_release_notes_match_the_selected_mode(self):
        notes = step(self.text, "Write mode-specific release notes")
        publish = step(self.text, "Publish complete release")
        self.assertIn(f"(${{{{ {SIGNED} && 'signed macOS and Windows setup' || 'unsigned' }}}})", publish)
        self.assertIn("body_path: ${{ runner.temp }}/iris-release-notes.md", publish)
        with tempfile.TemporaryDirectory() as tmp:
            for mode in ("unsigned", "signed"):
                with self.subTest(mode=mode):
                    result = run_step(notes, tmp, SIGNING_MODE=mode, RUNNER_TEMP=tmp,
                                      GITHUB_SERVER_URL="https://github.com",
                                      GITHUB_REPOSITORY="example/iris", GITHUB_REF_NAME="v1.2.3")
                    self.assertEqual(result.returncode, 0, result.stderr)
                    body = (Path(tmp) / "iris-release-notes.md").read_text(encoding="utf-8")
                    for marker in ("Windows protected your PC", "More info → Run anyway",
                                   "Smart App Control", "per-app bypass", "do not disable",
                                   "docs/release.md", "docs/release-ja.md"):
                        self.assertIn(marker, body)
                    if mode == "signed":
                        self.assertIn("Developer ID signed and notarized", body)
                        self.assertIn("setup installer is Authenticode-signed and timestamped", body)
                        self.assertIn("Iris.exe in the Windows ZIP is still unsigned", body)
                        self.assertNotIn("Unsigned release and OS warnings", body)
                    else:
                        for marker in ("Unsigned release and OS warnings", "not notarized",
                                       "ad-hoc signature", "Open Anyway"):
                            self.assertIn(marker, body)
                        self.assertNotIn("setup installer is Authenticode-signed", body)

    def test_all_platform_assets_and_checksums_remain_publication_gates(self):
        gate = step(self.text, "Verify complete release set")
        for marker in (
            "Iris-macos.zip", "Iris-macos.pkg", "Iris-linux-appdir.tar.gz",
            '"iris_${GITHUB_REF_NAME#v}_${DEB_ARCH}.deb"',
            "Iris-windows.zip", "Iris-windows-setup.exe", "$file.sha256",
            "diff -u", "sha256sum -c",
        ):
            with self.subTest(marker=marker):
                self.assertIn(marker, gate)
        publish = step(self.text, "Publish complete release")
        self.assertIn("fail_on_unmatched_files: true", publish)
        self.assertIn("files: dist/release/*", publish)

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

    def test_windows_export_only_forwards_credentials_in_signed_mode(self):
        windows = self.text.split("  windows-product-assets:\n", 1)[1].split("  package-windows:\n", 1)[0]
        self.assertIn("needs: release-preflight", windows)
        self.assertIn("export_release_assets: true", windows)
        self.assertIn(f"sign_windows_release: ${{{{ {SIGNED} }}}}", windows)
        names = ("PFX_BASE64", "PFX_PASSWORD", "TIMESTAMP_URL")
        self.assertEqual(self.text.count("secrets.IRIS_WINDOWS_SIGN_"), len(names))
        for suffix in names:
            name = "IRIS_WINDOWS_SIGN_" + suffix
            self.assertIn(f"{name}: ${{{{ {SIGNED} && secrets.{name} || '' }}}}", windows)

    def test_signed_installer_trust_evidence_reaches_publication_gates(self):
        for platform, verify, download, receipt in (
            ("macOS", "Verify final macOS installer trust", "Download macOS audit evidence",
             "macos-installer-trust.json"),
            ("Windows", "Verify final Windows installer Authenticode trust", "Download Windows audit evidence",
             "windows-installer-trust.json"),
        ):
            os_name = platform.lower()
            with self.subTest(platform=platform):
                check = "Gate publication on final " + platform + " installer trust"
                for name in (verify, check):
                    self.assertIn(f"        if: {SIGNED}", step(self.text, name))
                    self.assertIn(receipt, step(self.text, name))
                upload = step(self.text, f"Retain {os_name} audit evidence")
                self.assertIn(f"name: audit-{os_name}", upload)
                self.assertIn(f"${{{{ {SIGNED} && 'audit/{receipt}' || '' }}}}", upload)
                self.assertIn(f"name: audit-{os_name}", step(self.text, download))
                self.assertLess(self.text.index(check), self.text.index("Publish complete release"))

    def test_windows_publication_binds_a_verified_receipt_to_exact_setup_bytes(self):
        gate = step(self.text, "Gate publication on final Windows installer trust")
        with tempfile.TemporaryDirectory() as tmp:
            setup = Path(tmp) / "dist/release/Iris-windows-setup.exe"
            receipt = Path(tmp) / "audit/windows/windows-installer-trust.json"
            for path in (setup, receipt):
                path.parent.mkdir(parents=True)
            original = b"synthetic setup"
            record = dict(schema=1, artifact=setup.name, bytes=len(original),
                          sha256=hashlib.sha256(original).hexdigest(), verified=True)
            for payload, evidence, passes in (
                (original, record, True),
                (original, None, False),
                (original, dict(record, verified=False), False),
                (original, dict(record, artifact="wrong.exe"), False),
                (b"different bytes", record, False),
            ):
                with self.subTest(payload=payload, evidence=evidence):
                    setup.write_bytes(payload)
                    if evidence is None:
                        receipt.unlink()
                    else:
                        receipt.write_text(json.dumps(evidence), encoding="utf-8")
                    result = run_step(gate, tmp)
                    self.assertEqual(result.returncode == 0, passes, result.stderr)


if __name__ == "__main__":
    unittest.main(verbosity=2)
