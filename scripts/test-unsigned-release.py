#!/usr/bin/env python3
"""Offline contracts for the explicitly unsigned, complete release workflow."""
from pathlib import Path
import unittest

ROOT = Path(__file__).resolve().parents[1]
WORKFLOW = ROOT / ".github/workflows/release.yml"


def block(lines, start, end):
    return "\n".join(lines[lines.index(start):lines.index(end)])


class UnsignedRelease(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.lines = WORKFLOW.read_text(encoding="utf-8").splitlines()
        cls.text = "\n".join(cls.lines)

    def test_release_never_requests_publisher_signing_or_notarization(self):
        forbidden = (
            "secrets.IRIS_MACOS_", "secrets.IRIS_WINDOWS_SIGN_",
            "run: python3 scripts/macos-signing-provision.py",
            "Provision macOS signing credentials", "IRIS_MACOS_SIGNING_P12",
            "sign_windows_release:",
            "macos-installer-trust.py verify", "macos-installer-trust.py check",
            "windows-signing.py verify", "windows-installer-trust.json",
        )
        for token in forbidden:
            with self.subTest(token=token):
                self.assertNotIn(token, self.text)
        self.assertIn('IRIS_MACOS_SIGN_IDENTITY: "-"', self.text)

    def test_unsigned_label_and_platform_guidance_are_in_release_body(self):
        self.assertIn("name: Iris ${{ github.ref_name }} (unsigned)", self.text)
        body = "\n".join(self.lines[self.lines.index("          body: |") + 1:])
        for marker in (
            "Unsigned release and OS warnings", "not notarized", "ad-hoc signature",
            "Open Anyway", "Windows protected your PC", "More info → Run anyway",
            "Smart App Control", "per-app bypass", "do not disable",
            "docs/release.md", "docs/release-ja.md",
        ):
            with self.subTest(marker=marker):
                self.assertIn(marker, body)

    def test_all_platform_assets_and_checksums_remain_publication_gates(self):
        gate = block(self.lines, "      - name: Verify complete release set",
                     "      - name: Publish complete unsigned release")
        for marker in (
            "Iris-macos.zip", "Iris-macos.pkg", "Iris-linux-appdir.tar.gz",
            '"iris_${GITHUB_REF_NAME#v}_${DEB_ARCH}.deb"',
            "Iris-windows.zip", "Iris-windows-setup.exe", "$file.sha256",
            "diff -u", "sha256sum -c",
        ):
            with self.subTest(marker=marker):
                self.assertIn(marker, gate)
        publish = "\n".join(self.lines[self.lines.index(
            "      - name: Publish complete unsigned release"):])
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

    def test_windows_product_export_does_not_enable_optional_signing(self):
        windows = block(self.lines, "  windows-product-assets:", "  package-windows:")
        self.assertIn("export_release_assets: true", windows)
        self.assertNotIn("sign_windows_release", windows)
        self.assertNotIn("IRIS_WINDOWS_SIGN_", windows)


if __name__ == "__main__":
    unittest.main(verbosity=2)
