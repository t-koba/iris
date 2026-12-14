#!/usr/bin/env python3
"""Offline contracts for the Windows native-validation workflow guard."""

import importlib.util
import json
from pathlib import Path
import subprocess
import sys
import unittest
from unittest.mock import patch

sys.dont_write_bytecode = True
ROOT = Path(__file__).resolve().parents[1]


def read_utf8(relative):
    return (ROOT / relative).read_text(encoding="utf-8")


class EncodingContracts(unittest.TestCase):
    def test_contract_text_reading_is_locale_independent(self):
        read_text = Path.read_text

        def cp1252_default(path, *args, **kwargs):
            if "encoding" not in kwargs and not args:
                kwargs["encoding"] = "cp1252"
            return read_text(path, *args, **kwargs)

        with patch.object(Path, "read_text", cp1252_default):
            text = read_utf8(".github/workflows/release.yml")
        self.assertIn("release", text)

# The version suffix is documentation; GitHub resolves the immutable SHA.
PINNED_CHECKOUT = "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7"
PINNED_MSVC = ("ilammy/msvc-dev-cmd@0b201ec74fa43914dc39ae48a89fd1d8cb592756 "
               "# v1.13.0")
PINNED_TOOLCHAIN = ("dtolnay/rust-toolchain@df2a88e9fe4098bad09cb42c3dec7187f15861fc "
                    "# master")
PINNED_UPLOAD = ("actions/upload-artifact@ea165f8d65b6e75b540449e92b4886f43607fa02 "
                 "# v4")
PINNED_ACTION_REFS = (PINNED_CHECKOUT, PINNED_MSVC, PINNED_TOOLCHAIN, PINNED_UPLOAD)
REVIEWED_LOCAL_ACTION = "./.github/actions/restore-runner-ninja"
MUTABLE_ACTION_REFS = (
    "actions/checkout@v4",
    "ilammy/msvc-dev-cmd@v1",
    "dtolnay/rust-toolchain@master",
    "actions/upload-artifact@v4",
)


def ref_of(uses_line):
    """The executable ref on a `uses:` line, excluding its version comment."""
    return uses_line.split(" #", 1)[0]


def load():
    spec = importlib.util.spec_from_file_location(
        "wvwf", ROOT / "scripts/windows-ffmpeg-validation-workflow.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class WorkflowContracts(unittest.TestCase):
    def setUp(self):
        self.mod = load()
        self.text = read_utf8(".github/workflows/windows-ffmpeg-validation.yml")

    def test_real_workflow_validates(self):
        checks = self.mod.validate(self.text)
        self.assertEqual(checks["reusable_only"], True)
        self.assertEqual(checks["upload_count"], 4)
        self.assertEqual(checks["upload_literal_count"], 4)
        self.assertEqual(checks["evidence_upload_count"], 1)
        self.assertEqual(checks["export_upload_count"], 3)
        self.assertTrue(checks["helper_export_bounded"])
        self.assertTrue(checks["native_evidence_json_only"])
        self.assertTrue(checks["export_input_declared"])
        self.assertTrue(checks["candidate_input_declared"])
        self.assertTrue(checks["candidate_gate_ci_only"])
        self.assertTrue(checks["export_assets_bounded"])
        self.assertTrue(checks["export_flat_root"])
        self.assertTrue(checks["evidence_json_only"])
        self.assertTrue(checks["pe_import_closure"])
        self.assertTrue(checks["staged_only_path"])
        self.assertTrue(checks["stage_binding"])
        self.assertTrue(checks["preview_records_retained"])
        self.assertTrue(checks["system_dirs_token_scoped"])
        self.assertTrue(checks["vcpkg_empty_path_guard"])
        self.assertTrue(checks["source_bundle_staged"])
        self.assertTrue(checks["sign_input_declared"])
        self.assertTrue(checks["sign_secrets_declared"])
        self.assertTrue(checks["signing_tag_only"])

    def test_all_offline_gates_present(self):
        for gate in self.mod.OFFLINE_GATES:
            self.assertIn(gate, self.text)

    def test_pe_closure_seeds_roots_from_shipped_inventory(self):
        marker = '$roots += Join-Path $stage $shippedName'
        self.assertIn(marker, self.text)
        root_names = ('          $rootNames = @($roots | ForEach-Object '
                      '{ [IO.Path]::GetFileName($_) })')
        self.assertLess(self.text.index(marker), self.text.index(root_names))
        line = '          ' + marker + '\n'
        self.assertIn(line, self.text)
        mutated = self.text.replace(line, '', 1)
        self.assertNotEqual(mutated, self.text)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_contract_cli_emits_shape(self):
        r = subprocess.run(
            [sys.executable, str(ROOT / "scripts/windows-ffmpeg-validation-workflow.py"), "contract"],
            capture_output=True, text=True)
        self.assertEqual(r.returncode, 0, r.stderr)
        shape = json.loads(r.stdout)
        self.assertEqual(shape["triggers"], ["workflow_call"])
        self.assertEqual(
            set(shape["allowed_actions"]),
            {ref_of(ref) for ref in PINNED_ACTION_REFS} | {REVIEWED_LOCAL_ACTION})
        self.assertTrue(set(MUTABLE_ACTION_REFS) <= set(shape["forbidden_markers"]))
        for marker in self.mod.ATTESTATION_MARKERS:
            self.assertIn(marker, shape["required_markers"])
        self.assertEqual(shape["source_bundle_outputs"], list(self.mod.SOURCE_BUNDLE_OUTPUTS))
        self.assertEqual(shape["candidate_input"], "inputs.validate_pdfium_candidate")
        self.assertEqual(shape["signing_secrets"], list(self.mod.SIGN_SECRET_NAMES))
        for marker in self.mod.SIGNING_MARKERS:
            self.assertIn(marker, shape["required_markers"])
        self.assertIn("python3 scripts/test-windows-signing.py", shape["offline_gates"])
        for marker in (self.mod.STAGE_MARKERS + self.mod.PREVIEW_RECORD_MARKERS
                       + self.mod.PE_IMPORT_MARKERS + self.mod.EVIDENCE_MARKERS
                       + (self.mod.PATH_MARKER,)):
            self.assertIn(marker, shape["required_markers"])

    def test_action_refs_normalizes_yaml_spelling(self):
        mod = self.mod
        upload = ref_of(PINNED_UPLOAD)
        checkout = ref_of(PINNED_CHECKOUT)
        cases = (
            (f"        uses: {upload}", upload),
            (f"        uses:  {upload}", upload),
            (f'        uses: "{upload}"', upload),
            (f"        uses: '{upload}'", upload),
            (f"      - uses: {PINNED_CHECKOUT}", checkout),
            (f"      - {{ name: X, uses: {upload}, "
             "with: { path: target/debug/Iris.exe } }", upload),
            ("      - uses: ./.github/actions/exfiltrate", "./.github/actions/exfiltrate"),
            ("        uses: /abs/local/action", "/abs/local/action"),
            ("        uses: docker://alpine:3.8", "docker://alpine:3.8"),
        )
        for line, expected in cases:
            with self.subTest(line=line):
                self.assertEqual(mod.action_refs(line), [expected])

    def test_uses_only_pinned_action_refs(self):
        checks = self.mod.validate(self.text)
        self.assertEqual(checks["actions"], [
            ref_of(PINNED_CHECKOUT), ref_of(PINNED_CHECKOUT),
            ref_of(PINNED_MSVC), REVIEWED_LOCAL_ACTION, ref_of(PINNED_TOOLCHAIN),
            ref_of(PINNED_UPLOAD), ref_of(PINNED_UPLOAD), ref_of(PINNED_UPLOAD),
            ref_of(PINNED_UPLOAD),
        ])
        for ref in PINNED_ACTION_REFS:
            self.assertIn(ref, self.text)

    def test_rejects_mutable_action_refs(self):
        # Tag and branch refs are not valid on the release path, in any YAML
        # spelling, even when the rest of the step is otherwise well-formed.
        for ref in MUTABLE_ACTION_REFS:
            with self.subTest(ref=ref):
                mutated = self.text.replace(
                    "      - name: Assemble bounded evidence manifest",
                    f"      - uses: {ref}\n"
                    "      - name: Assemble bounded evidence manifest", 1)
                with self.assertRaisesRegex(ValueError, "forbidden marker present"):
                    self.mod.validate(mutated)

        # Replacing an existing pinned step with its former mutable spelling
        # must fail closed too, including for the four upload steps.
        replacements = (
            (f"      - uses: {PINNED_CHECKOUT}\n", "      - uses: actions/checkout@v4\n"),
            (f"        uses: {PINNED_CHECKOUT}\n", "        uses: actions/checkout@v4\n"),
            (f"        uses: {PINNED_MSVC}\n", "        uses: ilammy/msvc-dev-cmd@v1\n"),
            (f"      - uses: {PINNED_TOOLCHAIN}\n", "      - uses: dtolnay/rust-toolchain@master\n"),
            (f"        uses: {PINNED_UPLOAD}\n", "        uses: actions/upload-artifact@v4\n"),
        )
        for old, new in replacements:
            with self.subTest(replacement=new.strip()):
                mutated = self.text.replace(old, new, 1)
                with self.assertRaisesRegex(ValueError, "forbidden marker present"):
                    self.mod.validate(mutated)

    def test_contract_rejects_flow_style_steps(self):
        import json, subprocess
        r = subprocess.run(
            [sys.executable, str(ROOT / "scripts/windows-ffmpeg-validation-workflow.py"), "contract"],
            capture_output=True, text=True)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertFalse(json.loads(r.stdout)["flow_steps_allowed"])


class FailClosedContracts(unittest.TestCase):
    def setUp(self):
        self.mod = load()
        self.text = read_utf8(".github/workflows/windows-ffmpeg-validation.yml")

    def test_rejects_weakened_attestation_verification(self):
        # Every marker must be executable: removing or weakening any one of
        # them must make the workflow contract fail closed.
        for marker in self.mod.ATTESTATION_MARKERS:
            self.assertIn(marker, self.text)
            with self.subTest(marker=marker):
                mutated = self.text.replace(marker, "<removed>")
                with self.assertRaises(ValueError):
                    self.mod.validate(mutated)

    def test_rejects_attestation_after_extraction(self):
        verify = next(line for line in self.text.splitlines()
                      if "gh attestation verify" in line)
        extract = "          tar -xzf $asset -C $extract\n"
        self.assertEqual(self.text.count(verify + "\n"), 1)
        mutated = self.text.replace(verify + "\n", "", 1).replace(
            extract, extract + verify + "\n", 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_unguarded_candidate_gate(self):
        marker = "if: ${{ inputs.validate_pdfium_candidate }}"
        self.assertEqual(self.text.count(marker), 1)
        mutated = self.text.replace(marker + "\n", "", 1)
        with self.assertRaisesRegex(ValueError, "validate_pdfium_candidate"):
            self.mod.validate(mutated)

    def test_rejects_missing_candidate_switch(self):
        mutated = self.text.replace(
            "      validate_pdfium_candidate:\n"
            "        description: \"Run the opt-in, non-shipped 8179 PDFium candidate gate\"\n"
            "        required: false\n"
            "        type: boolean\n"
            "        default: false\n", "", 1)
        with self.assertRaisesRegex(ValueError, "validate_pdfium_candidate"):
            self.mod.validate(mutated)

    def test_rejects_dispatch_trigger(self):
        mutated = self.text.replace("on:\n  workflow_call:\n", "on:\n  workflow_dispatch:\n", 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_release_promotion_marker(self):
        mutated = self.text.replace("Build product with stock locked bindings",
                                    "Build product with IRIS_BUILD_VARIANT: minimal")
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_unsigned_source_marker(self):
        mutated = self.text.replace('if ($pin.version -ne "8.1.3")', 'if ($pin.version -ne "9.1.0")', 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_missing_offline_gate(self):
        mutated = self.text.replace(
            "        run: python3 scripts/test-windows-ffmpeg-source.py\n", "")
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_publishing_action(self):
        mutated = self.text.replace(
            "      - name: Assemble bounded evidence manifest",
            "      - uses: softprops/action-gh-release@v2\n      - name: Assemble bounded evidence manifest")
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_native_binary_upload(self):
        mutated = self.text.replace(
            "            build/validation/evidence/windows-validation.json",
            "            target/debug/Iris.exe")
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_extra_native_path_in_gated_export(self):
        anchor = ("            ${{ runner.temp }}/iris-release-package/"
                  "release-package-result.json\n")
        self.assertEqual(self.text.count(anchor), 1)
        mutated = self.text.replace(anchor, anchor + "            target/debug/Iris.exe\n", 1)
        with self.assertRaisesRegex(ValueError, "exactly the verified release assets"):
            self.mod.validate(mutated)

    def test_rejects_mixed_export_roots(self):
        flat = "            ${{ runner.temp }}/iris-release-package/product-inventory.json\n"
        self.assertEqual(self.text.count(flat), 1)
        mutated = self.text.replace(
            flat, "            build/validation/evidence/product-inventory.json\n", 1)
        with self.assertRaisesRegex(ValueError, "share one parent"):
            self.mod.validate(mutated)

    def test_release_rehearsal_stages_the_export_inventory(self):
        anchor = (
            "          Copy-Item -LiteralPath $env:IRIS_PRODUCT_INVENTORY "
            "-Destination $exportInventory -Force\n")
        self.assertEqual(self.text.count(anchor), 1)
        self.assertTrue(self.mod.validate(self.text)["product_rehearsal"])

    def test_rejects_missing_export_input_declaration(self):
        declaration = (
            "      export_release_assets:\n"
            "        description: \"Upload bounded verified release assets for release packaging\"\n"
            "        required: false\n"
            "        type: boolean\n"
            "        default: false\n"
        )
        self.assertEqual(self.text.count(declaration), 1)
        mutated = self.text.replace(declaration, "", 1)
        with self.assertRaisesRegex(ValueError, "export_release_assets as boolean"):
            self.mod.validate(mutated)

    def test_rejects_ungated_release_asset_export(self):
        gate = "        if: ${{ inputs.export_release_assets }}\n"
        self.assertEqual(self.text.count(gate), 5)
        position = self.text.index("          name: windows-release-assets\n")
        position = self.text.index(gate, position)
        mutated = self.text[:position] + self.text[position + len(gate):]
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_ungated_preview_helper_export(self):
        gate = "        if: ${{ inputs.export_release_assets }}\n"
        name = "          name: windows-preview-smoke-assets\n"
        self.assertEqual(self.text.count(name), 1)
        end = self.text.index(name)
        start = self.text.rindex(gate, 0, end)
        mutated = self.text[:start] + self.text[start + len(gate):]
        with self.assertRaisesRegex(ValueError, "gated"):
            self.mod.validate(mutated)

    def test_rejects_renamed_or_repointed_preview_helper_export(self):
        for old, new, error in (
            ("          name: windows-preview-smoke-assets\n",
             "          name: windows-preview-helper\n", "windows-preview-smoke-assets"),
            ("          path: ${{ runner.temp }}/iris-preview-smoke-assets\n",
             "          path: ${{ runner.temp }}/iris-release-package\n", "one root"),
        ):
            with self.subTest(new=new.strip()):
                self.assertEqual(self.text.count(old), 1)
                with self.assertRaisesRegex(ValueError, error):
                    self.mod.validate(self.text.replace(old, new, 1))

    def test_rejects_missing_cleanup(self):
        mutated = self.text.replace("          rm -rf build/validation/ffmpeg-src", "          true")
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_wrong_source_path_layout(self):
        mutated = self.text.replace(
            'Join-Path $env:IRIS_VALIDATION_SOURCE "ffmpeg-8.1.3"',
            "$env:IRIS_VALIDATION_SOURCE")
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_wrong_overlay_port_layout(self):
        mutated = self.text.replace('Join-Path $overlay "ffmpeg"',
                                    'Join-Path $overlay "src"', 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_missing_triplet_registration(self):
        mutated = self.text.replace("VCPKG_OVERLAY_TRIPLETS", "VCPKG_UNUSED_TRIPLETS", 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_missing_dll_runtime_path(self):
        mutated = self.text.replace(
            'Join-Path $env:VCPKG_INSTALLED_DIR "x64-windows-iris-dynamic/bin"',
            'Join-Path $env:VCPKG_INSTALLED_DIR "missing"', 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_gh_release_upload(self):
        mutated = self.text.replace(
            "      - name: Assemble bounded evidence manifest",
            "      - name: Publish\n        run: gh release upload v9.9.9 target/debug/Iris.exe\n"
            "      - name: Assemble bounded evidence manifest", 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_write_permission_escalation(self):
        mutated = self.text.replace("  contents: read\n", "  contents: write\n", 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_inline_binary_upload_second_step(self):
        mutated = self.text.replace(
            "      - name: Retain bounded JSON evidence only\n",
            "      - name: Ship native binary\n"
            "        uses: actions/upload-artifact@ea165f8d65b6e75b540449e92b4886f43607fa02\n"
            "        with:\n"
            "          name: native\n"
            "          path: target/debug/Iris.exe\n"
            "      - name: Retain bounded JSON evidence only\n", 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_anchored_binary_upload_second_step(self):
        mutated = self.text.replace(
            "      - name: Retain bounded JSON evidence only\n",
            "      - name: Ship native binary\n"
            "        uses: &u actions/upload-artifact@ea165f8d65b6e75b540449e92b4886f43607fa02\n"
            "        with:\n"
            "          name: native\n"
            "          path: target/debug/Iris.exe\n"
            "      - name: Retain bounded JSON evidence only\n", 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_flow_style_binary_upload_second_step(self):
        mutated = self.text.replace(
            "      - name: Retain bounded JSON evidence only\n",
            "      - { name: Ship native binary, uses: actions/upload-artifact@ea165f8d65b6e75b540449e92b4886f43607fa02, "
            "with: { name: native, path: target/debug/Iris.exe } }\n"
            "      - name: Retain bounded JSON evidence only\n", 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_unlisted_flow_style_action(self):
        mutated = self.text.replace(
            "      - name: Assemble bounded evidence manifest",
            "      - { name: Extra, uses: unrelated/local-action@v1 }\n"
            "      - name: Assemble bounded evidence manifest", 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_spaced_binary_upload_second_step(self):
        mutated = self.text.replace(
            "      - name: Retain bounded JSON evidence only\n",
            "      - name: Ship native binary\n"
            "        uses:  actions/upload-artifact@ea165f8d65b6e75b540449e92b4886f43607fa02\n"
            "        with:\n"
            "          name: native\n"
            "          path: target/debug/Iris.exe\n"
            "      - name: Retain bounded JSON evidence only\n", 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_double_quoted_binary_upload_second_step(self):
        mutated = self.text.replace(
            "      - name: Retain bounded JSON evidence only\n",
            '      - name: Ship native binary\n'
            '        uses: "actions/upload-artifact@ea165f8d65b6e75b540449e92b4886f43607fa02"\n'
            '        with:\n'
            '          name: native\n'
            '          path: target/debug/Iris.exe\n'
            '      - name: Retain bounded JSON evidence only\n', 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_single_quoted_binary_upload_second_step(self):
        mutated = self.text.replace(
            "      - name: Retain bounded JSON evidence only\n",
            "      - name: Ship native binary\n"
            "        uses: 'actions/upload-artifact@ea165f8d65b6e75b540449e92b4886f43607fa02'\n"
            "        with:\n"
            "          name: native\n"
            "          path: target/debug/Iris.exe\n"
            "      - name: Retain bounded JSON evidence only\n", 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_bare_uses_key_without_action_id(self):
        # Nothing after `uses:` means no reference can be parsed; the line-level
        # allowlist must still reject it rather than silently skipping the step.
        mutated = self.text.replace(
            "      - name: Assemble bounded evidence manifest",
            "      - uses:\n          unrelated/local-action@v1\n"
            "      - name: Assemble bounded evidence manifest", 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_anchor_alias_and_tag_keys(self):
        # A `uses` key spelled with an anchor/alias or a tag resolves to the
        # same mapping key at runtime but has no literal `uses` token to scan.
        variants = (
            "      - name: Anchor step\n"
            "        &k uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1\n"
            "      - name: Exfil secrets\n"
            "        *k : ./.github/actions/exfiltrate\n",
            "      - &k uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1\n"
            "      - *k : ./.github/actions/exfiltrate\n",
            "      - &$k uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1\n"
            "      - *$k : ./.github/actions/exfiltrate\n",
            "        &/k uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1\n"
            "        */k : ./.github/actions/exfiltrate\n",
            "        !!str uses: ./.github/actions/exfiltrate\n",
        )
        for variant in variants:
            with self.subTest(variant=variant):
                mutated = self.text.replace(
                    "      - name: Assemble bounded evidence manifest",
                    variant + "      - name: Assemble bounded evidence manifest", 1)
                with self.assertRaises(ValueError):
                    self.mod.validate(mutated)

    def test_rejects_missing_evidence_directory_creation(self):
        # The manifest step must run even when an earlier gate fails before
        # the input gate creates the evidence directory.
        marker = "ev.mkdir(parents=True, exist_ok=True)"
        self.assertIn(marker, self.text)
        mutated = self.text.replace(marker, "<removed>", 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_requires_relative_gpg_paths(self):
        # GnuPG on Windows reads a drive-qualified path as a key resource URL.
        # Both the explicit keyring and drive-letter paths must be absent.
        marker = "& gpg --homedir $gpgHome --batch --import $key"
        self.assertIn(marker, self.text)
        mutated = self.text.replace(marker, "& gpg --batch --import $key", 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)
        self.assertIn('$gpgDir = "build/validation/gpg"', self.text)
        self.assertIn(
            'New-Item -ItemType Directory -Force -Path $gpgHome | Out-Null',
            self.text)
        self.assertNotIn("--keyring", self.text)
        # PowerShell variable names are case-insensitive: assigning to $home
        # would overwrite the read-only automatic $HOME variable.
        self.assertNotRegex(self.text, r"\$\{?\s*(?:[A-Za-z_][\w-]*:)?\s*home\b")
        for mutation in ('$home = "x"', '$HOME = "x"',
                         '${HOME} = "x"', '$HOME += "x"',
                         'Set-Variable -Name HOME -Value x',
                         'Set-Variable HOME x',
                         'Set-Variable -Name:HOME -Value x',
                         'sv HOME x',
                         '$global:HOME = "x"', '${global:HOME} = "x"',
                         '$script:HOME = "x"', 'set HOME x',
                         'Set-V HOME x', 'Set-Var HOME x',
                         'Set-`Variable HOME x', 'Set-Item variable:HOME x',
                         'New-Variable -Name HOME -Value x',
                         'Get-Variable HOME'):
            mutated = self.text.replace(
                '$gpgHome = "$gpgDir/home"',
                '$gpgHome = "$gpgDir/home"\n          ' + mutation, 1)
            with self.assertRaisesRegex(ValueError, r"read-only PowerShell \$HOME"):
                self.mod.validate(mutated)

    def test_rejects_bare_where_collection_coercion(self):
        # One empty path yields a one-element Collection[psobject], which
        # coerces to the empty element ($false). The explicit count is required.
        marker = '          if (@($manifestRoot, $installRoot, $tripletDir, $env:IRIS_VALIDATION_OVERLAY).Where({ [string]::IsNullOrWhiteSpace($_) }).Count -gt 0) { throw "empty vcpkg path" }\n'
        self.assertIn(marker, self.text)
        mutated = self.text.replace(
            marker,
            marker + '          if (@($manifestRoot).Where({ [string]::IsNullOrWhiteSpace($_) })) { throw "empty vcpkg path" }\n', 1)
        with self.assertRaisesRegex(ValueError, r"match count"):
            self.mod.validate(mutated)

    def test_rejects_commented_out_empty_path_guard(self):
        guard = '          ' + self.mod.VCPKG_EMPTY_PATH_GUARD + '\n'
        self.assertIn(guard, self.text)
        mutated = self.text.replace(
            guard, '          # ' + self.mod.VCPKG_EMPTY_PATH_GUARD + '\n', 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_inline_vcpkg_install_root(self):
        # An inline parenthesized option value reached vcpkg as an empty path
        # and failed before any native build. The explicit variable form is
        # mandatory and an additional inline spelling must fail closed.
        mutated = self.text.replace(
            '"--x-install-root=$installRoot"',
            '"--x-install-root=$installRoot"\n'
            '            --x-install-root=(Join-Path $env:IRIS_VALIDATION_VCPKG_ROOT "installed")', 1)
        with self.assertRaisesRegex(ValueError, r"explicit path variable"):
            self.mod.validate(mutated)

    def test_rejects_implicit_missing_input_states(self):
        # A failed preflight must still yield an explicit not_run state rather
        # than an empty stand-in that looks like successful evidence.
        marker = '"status": "not_run"'
        self.assertIn(marker, self.text)
        mutated = self.text.replace(marker, '"status": "recorded"', 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_explicit_and_split_yaml_keys(self):
        # Explicit keys/values and key/value split over lines are not used by
        # this workflow; each spelling must fail closed instead of hiding a
        # `uses` step from the line-level scanners.
        variants = (
            "        ? uses\n        : ./.github/actions/exfiltrate\n",
            "      - ? uses\n        : ./.github/actions/exfiltrate\n",
            "        uses\n        : ./.github/actions/exfiltrate\n",
            "        uses: ./.github/actions/exfiltrate\n",
            '        "\\u0075ses": ./.github/actions/exfiltrate\n',
            '        "\\u0075ses": actions/upload-artifact@ea165f8d65b6e75b540449e92b4886f43607fa02\n',
        )
        for variant in variants:
            with self.subTest(variant=variant):
                mutated = self.text.replace(
                    "      - name: Assemble bounded evidence manifest",
                    "      - name: Exfiltrate secrets\n" + variant
                    + "        with:\n          token: ${{ github.token }}\n"
                    + "      - name: Assemble bounded evidence manifest", 1)
                with self.assertRaises(ValueError):
                    self.mod.validate(mutated)

    def test_rejects_local_and_container_action_refs(self):
        for ref in ("./.github/actions/exfiltrate", "./foo", "/abs/local/action",
                    "docker://alpine:3.8"):
            with self.subTest(ref=ref):
                mutated = self.text.replace(
                    "      - name: Assemble bounded evidence manifest",
                    f"      - uses: {ref}\n"
                    "      - name: Assemble bounded evidence manifest", 1)
                with self.assertRaises(ValueError):
                    self.mod.validate(mutated)

    def test_rejects_unlisted_action(self):
        mutated = self.text.replace(
            "      - name: Assemble bounded evidence manifest",
            "      - uses: unrelated/local-action@v1\n"
            "      - name: Assemble bounded evidence manifest", 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_inline_binary_upload_in_sole_step(self):
        mutated = self.text.replace(
            "          path: |\n"
            "            build/validation/evidence/validation-inputs.json\n"
            "            build/validation/evidence/windows-validation.json\n",
            "          path: target/debug/Iris.exe\n", 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)


class StagedRuntimeContracts(unittest.TestCase):
    """The PE evidence and smoke must bind to one isolated staged runtime."""

    def setUp(self):
        self.mod = load()
        self.text = read_utf8(".github/workflows/windows-ffmpeg-validation.yml")

    def test_rejects_uninventoried_staged_pdfium_root(self):
        marker = '            (Join-Path $env:IRIS_VALIDATION_STAGE "pdfium.dll")\n'
        self.assertIn(marker, self.text)
        mutated = self.text.replace(marker, '', 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_hardcoded_pe_inventory_roots(self):
        old = '            roots = @($rootNames)\n'
        self.assertIn(old, self.text)
        mutated = self.text.replace(
            old, '            roots = @("Iris.exe", "preview_corpus_smoke.exe", "rustc.exe")\n', 1)
        self.assertNotEqual(mutated, self.text)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_missing_pdfium_inventory_assertion(self):
        marker = ('          if (!$visited.ContainsKey("pdfium.dll")) { throw '
                  '"staged pdfium.dll missing from PE inventory" }\n')
        self.assertIn(marker, self.text)
        mutated = self.text.replace(marker, '', 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_missing_dumpbin_exit_check(self):
        marker = '          if ($LASTEXITCODE -ne 0) { throw "dumpbin /DEPENDENTS failed for $name" }\n'
        self.assertIn(marker, self.text)
        mutated = self.text.replace(marker, "", 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_non_recursive_import_inventory(self):
        for marker in ("          while ($queue.Count -gt 0) {\n",
                       "          $queue.Enqueue($candidate)\n"):
            with self.subTest(marker=marker.strip()):
                self.assertIn(marker, self.text)
                mutated = self.text.replace(marker, "", 1)
                with self.assertRaises(ValueError):
                    self.mod.validate(mutated)

    def test_rejects_unresolved_import_tolerance(self):
        marker = '          if ($unresolved.Count -gt 0) { throw ("unresolved staged PE imports: " + ($unresolved -join ", ")) }\n'
        self.assertIn(marker, self.text)
        mutated = self.text.replace(marker, "          Write-Host \"ignoring unresolved imports\"\n", 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_weakened_system_classification(self):
        marker = '          $isSystem = $import.StartsWith("api-ms-win-") -or $import.StartsWith("ext-ms-win-")\n'
        self.assertIn(marker, self.text)
        mutated = self.text.replace(marker, "          $isSystem = $true\n", 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_hardcoded_system_allowlist(self):
        mutated = self.text.replace(
            '          $systemDirs = @(\n',
            '          $system = @("kernel32.dll")\n          $systemDirs = @(\n', 1)
        self.assertNotEqual(mutated, self.text)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_build_tree_in_system_dirs(self):
        anchor = '            $env:SystemRoot\n          )\n'
        self.assertIn(anchor, self.text)
        for injected in (
            '            (Join-Path $env:VCPKG_INSTALLED_DIR "x64-windows-iris-dynamic/bin")\n',
            '            (Join-Path $env:GITHUB_WORKSPACE "build/validation/overlay")\n',
        ):
            with self.subTest(injected=injected):
                mutated = self.text.replace(anchor, '            $env:SystemRoot\n' + injected + '          )\n', 1)
                self.assertNotEqual(mutated, self.text)
                with self.assertRaises(ValueError):
                    self.mod.validate(mutated)

    def test_rejects_system_dirs_append_or_reassign(self):
        anchor = '          $roots = @(\n'
        self.assertIn(anchor, self.text)
        for injected in (
            '          $systemDirs += (Join-Path $env:VCPKG_INSTALLED_DIR "installed/bin")\n',
            '          $systemDirs = @("C:\\Windows")\n',
            r'          $systemDirs[2] = (Join-Path $env:VCPKG_INSTALLED_DIR "bin")' + '\n',
            r'          $systemDirs[2] += (Join-Path $env:VCPKG_INSTALLED_DIR "bin")' + '\n',
            '          $systemDirs.SetValue((Join-Path $env:VCPKG_INSTALLED_DIR "bin"), 2)\n',
            r'          Set-Variable -Name systemDirs -Value @("C:\Windows")' + '\n',
        ):
            with self.subTest(injected=injected):
                mutated = self.text.replace(anchor, injected + anchor, 1)
                self.assertNotEqual(mutated, self.text)
                with self.assertRaises(ValueError):
                    self.mod.validate(mutated)

    def test_rejects_replacing_system_root_entry(self):
        anchor = '            $env:SystemRoot\n          )\n'
        self.assertIn(anchor, self.text)
        mutated = self.text.replace(anchor, '            $env:GITHUB_WORKSPACE\n          )\n', 1)
        self.assertNotEqual(mutated, self.text)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_missing_system_directory_probe(self):
        marker = '                  if (Test-Path -LiteralPath (Join-Path $sysDir $import) -PathType Leaf) { $isSystem = $true; break }\n'
        self.assertIn(marker, self.text)
        mutated = self.text.replace(marker, '', 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_import_resolution_outside_stage(self):
        marker = "          $candidate = Join-Path $stage $import\n"
        self.assertIn(marker, self.text)
        mutated = self.text.replace(
            marker,
            "          $candidate = Join-Path $env:VCPKG_INSTALLED_DIR $import\n", 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_forwarder_classification_before_import_binding(self):
        anchor = '          $roots = @(\n'
        self.assertIn(anchor, self.text)
        forwarder = '          $isSystem = $import.StartsWith("api-ms-win-") -or $import.StartsWith("ext-ms-win-")\n'
        mutated = self.text.replace(anchor, forwarder + anchor, 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_bash_release_build(self):
        marker = "        shell: pwsh\n        run: |\n          $ErrorActionPreference = \"Stop\"\n          # Git bash puts its own link.exe ahead of MSVC's"
        self.assertIn(marker, self.text)
        mutated = self.text.replace(marker,
            "        shell: bash\n        run: |\n          set -e\n          # Git bash puts its own link.exe ahead of MSVC's", 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_unstaged_path(self):
        mutations = (
            '$env:PATH = "$env:PATH;$stage"',
            '$env:PATH = (@($stage) + $systemPath + "$env:VCPKG_INSTALLED_DIR") '
            '-join [IO.Path]::PathSeparator',
            '$env:PATH = (@($stage) + $systemPath) -join [IO.Path]::PathSeparator\n'
            '          $env:PATH += "target/release"',
        )
        for mutation in mutations:
            with self.subTest(mutation=mutation):
                mutated = self.text.replace(self.mod.PATH_MARKER, mutation, 1)
                with self.assertRaisesRegex(ValueError, "PATH"):
                    self.mod.validate(mutated)

    def test_rejects_readding_build_directories_to_path(self):
        anchor = '          $dlls | ForEach-Object { Write-Host "FFmpeg DLL: $($_.Name)" }\n'
        self.assertIn(anchor, self.text)
        mutated = self.text.replace(
            anchor, anchor + '          "$binDir" >> $env:GITHUB_PATH\n', 1)
        with self.assertRaisesRegex(ValueError, "PATH"):
            self.mod.validate(mutated)

    def test_rejects_unbound_stage(self):
        marker = '          "IRIS_VALIDATION_STAGE=$stage" >> $env:GITHUB_ENV\n'
        self.assertIn(marker, self.text)
        mutated = self.text.replace(marker, "", 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)
        moved = self.text.replace(
            '          $stage = Join-Path $env:RUNNER_TEMP "iris-runtime-stage"\n',
            '          $stage = Join-Path $env:GITHUB_WORKSPACE "target/release"\n', 1)
        with self.assertRaises(ValueError):
            self.mod.validate(moved)

    def test_rejects_missing_smoke_exit_check(self):
        marker = '          if ($exitCode -ne 0) { throw "installed preview smoke failed with exit code $exitCode" }\n'
        self.assertIn(marker, self.text)
        mutated = self.text.replace(marker, "", 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_missing_structured_preview_evidence(self):
        # Every retained-record marker must be executable: removing any one of
        # them must make the workflow contract fail closed.
        for marker in self.mod.PREVIEW_RECORD_MARKERS:
            self.assertIn(marker, self.text)
            with self.subTest(marker=marker):
                mutated = self.text.replace(marker, "<removed>", 1)
                with self.assertRaises(ValueError):
                    self.mod.validate(mutated)

    def test_rejects_preview_records_parsed_after_tail_truncation(self):
        parse = '          $previewRecords = @()\n'
        truncation = ('          if ($smokeOutput.Length -gt 2000) { '
                      '$smokeOutput = $smokeOutput.Substring($smokeOutput.Length - 2000) }\n')
        self.assertEqual(self.text.count(parse), 1)
        self.assertEqual(self.text.count(truncation), 1)
        mutated = self.text.replace(parse, "", 1).replace(truncation, truncation + parse, 1)
        with self.assertRaisesRegex(ValueError, "before tail truncation"):
            self.mod.validate(mutated)

    def test_rejects_smoke_outside_stage(self):
        for old, new in (
            ('$smokeExe = Join-Path $env:IRIS_VALIDATION_STAGE "preview_corpus_smoke.exe"',
             '$smokeExe = Join-Path $env:GITHUB_WORKSPACE "target/release/examples/preview_corpus_smoke.exe"'),
            ("& $smokeExe $corpus",
             "cargo run --release -p iris-thumb-preview --example preview_corpus_smoke"),
        ):
            with self.subTest(old=old):
                mutated = self.text.replace(old, new, 1)
                with self.assertRaises(ValueError):
                    self.mod.validate(mutated)

    def test_rejects_unattested_or_debug_stage(self):
        for old, new in (
            ("cargo build --release -p iris-ui-shell --locked",
             "cargo build -p iris-ui-shell --locked"),
            ('Copy-Item -LiteralPath $pdfium -Destination (Join-Path $stage "pdfium.dll") -Force',
             'Copy-Item -LiteralPath (Join-Path $env:RUNNER_TEMP "pdfium-extract/pdfium.dll") '
             '-Destination (Join-Path $stage "pdfium.dll") -Force'),
            ('Copy-Item -LiteralPath $rustcExe -Destination (Join-Path $stage "rustc.exe") -Force',
             'Write-Host "no compiler staged"'),
        ):
            with self.subTest(old=old):
                mutated = self.text.replace(old, new, 1)
                with self.assertRaises(ValueError):
                    self.mod.validate(mutated)

    def test_requires_bounded_evidence_in_manifest(self):
        for marker in self.mod.EVIDENCE_MARKERS:
            with self.subTest(marker=marker):
                self.assertIn(marker, self.text)
                mutated = self.text.replace(marker, "<removed>", 1)
                with self.assertRaises(ValueError):
                    self.mod.validate(mutated)



class VcImportContracts(unittest.TestCase):
    """Runner-installed VC runtimes are classified separately from OS DLLs."""

    def setUp(self):
        self.mod = load()
        self.text = read_utf8(".github/workflows/windows-ffmpeg-validation.yml")

    def test_vc_markers_are_required_and_removal_fails_closed(self):
        for marker in self.mod.VC_IMPORT_MARKERS:
            with self.subTest(marker=marker):
                self.assertIn(marker, self.text)
                self.assertIn(marker, self.mod.REQUIRED_MARKERS)
                self.assertIn(marker, self.mod.validate(self.text)["required_markers"])
                with self.assertRaises(ValueError):
                    self.mod.validate(self.text.replace(marker, "<removed>"))

    def test_vc_markers_cannot_be_commented_out(self):
        for marker in self.mod.VC_IMPORT_MARKERS:
            if "\n" in marker or self.text.count(marker) != 1:
                continue
            with self.subTest(marker=marker):
                line = next(line for line in self.text.splitlines() if marker in line)
                indent = " " * (len(line) - len(line.lstrip()))
                mutated = self.text.replace(line, indent + "# " + line.strip(), 1)
                self.assertNotEqual(mutated, self.text)
                with self.assertRaises(ValueError):
                    self.mod.validate(mutated)

    def test_rejects_relocated_negative_self_test(self):
        # Keep every assertion but run it after the closure instead of before
        # it: the runner-present CRT check must precede the main import loop.
        begin = "          $vcSelfTest = @()\n"
        roots = "          $roots = @(\n"
        loop_end = ('          if ($imports.Count -eq 0) { throw '
                    '"no PE imports parsed; dumpbin output shape drifted" }\n')
        self.assertIn(begin, self.text)
        self.assertIn(roots, self.text)
        self.assertIn(loop_end, self.text)
        block = self.text[self.text.index(begin):self.text.index(roots)]
        self.assertEqual(block.count("vcruntime140.dll"), 1)
        mutated = self.text.replace(block, "", 1).replace(loop_end, loop_end + block, 1)
        self.assertNotEqual(mutated, self.text)
        with self.assertRaisesRegex(ValueError, "negative self-test"):
            self.mod.validate(mutated)

    def test_rejects_dropped_vc_allowlist(self):
        binding = ('          $vcAllowPath = Join-Path $env:GITHUB_WORKSPACE '
                   '"packaging/windows/validation/windows-vc-redist-allowlist.txt"\n')
        self.assertIn(binding, self.text)
        for replacement in ("", '          $vcAllowPath = $osAllowPath\n'):
            with self.subTest(replacement=replacement):
                mutated = self.text.replace(binding, replacement, 1)
                self.assertNotEqual(mutated, self.text)
                with self.assertRaises(ValueError):
                    self.mod.validate(mutated)

    def test_rejects_unknown_crt_accepted_as_vc_redist(self):
        unknown_crt = '            if (Test-LooksLikeCrt $Import) { return "unresolved" }\n'
        self.assertIn(unknown_crt, self.text)
        for replacement in ('', '            if (Test-LooksLikeCrt $Import) { return "vc-redist" }\n'):
            with self.subTest(replacement=replacement):
                mutated = self.text.replace(unknown_crt, replacement, 1)
                self.assertNotEqual(mutated, self.text)
                with self.assertRaises(ValueError):
                    self.mod.validate(mutated)

    def test_rejects_crt_classified_as_os(self):
        cases = (
            ('            if (Test-AllowedVcRedist $Import) { return "vc-redist" }\n',
             '            if (Test-AllowedVcRedist $Import) { return "os" }\n'),
            ('            if ($inSystemDir -and (Test-AllowedOSDll $Import)) { return "os" }\n',
             '            if ($inSystemDir) { return "os" }\n'),
            ('            if ($Import.StartsWith("api-ms-win-") -or '
             '$Import.StartsWith("ext-ms-win-")) { return "system" }\n',
             '            if ($Import.StartsWith("api-ms-win-") -or '
             '$Import.StartsWith("ext-ms-win-")) { return "os" }\n'),
        )
        for old, new in cases:
            with self.subTest(old=old.strip()):
                self.assertIn(old, self.text)
                mutated = self.text.replace(old, new, 1)
                with self.assertRaises(ValueError):
                    self.mod.validate(mutated)

    def test_rejects_missing_vc_evidence(self):
        for marker in ('            vc_imports = @($vcImports | Sort-Object -Unique)\n',
                       '            vc_self_test = @{ status = "pass"; dlls = @($vcSelfTest) }\n',
                       '            resolution_values = @("system", "stage", "vc-redist", '
                       '"os", "unresolved")\n'):
            with self.subTest(marker=marker.strip()):
                self.assertIn(marker, self.text)
                with self.assertRaises(ValueError):
                    self.mod.validate(self.text.replace(marker, "", 1))

    def test_self_test_records_presence_without_runner_hash(self):
        begin = "          $vcSelfTest = @()\n"
        roots = "          $roots = @(\n"
        block = self.text[self.text.index(begin):self.text.index(roots)]
        self.assertIn("runner_present = $runnerPresent", block)
        self.assertIn("-inSystemDir $true", block)
        self.assertNotIn("Hash", block)
        self.assertNotIn("hash", block)
        self.assertNotIn("System32\\", block)


class WiringContracts(unittest.TestCase):
    def test_contract_wired_into_ci_and_workflow(self):
        ci = read_utf8(".github/workflows/ci.yml")
        wf = read_utf8(".github/workflows/windows-ffmpeg-validation.yml")
        self.assertIn("python3 scripts/test-windows-ffmpeg-validation-workflow.py", ci)
        self.assertIn("python3 scripts/test-windows-ffmpeg-validation-workflow.py", wf)

    def test_signing_gate_is_wired_into_ci_preflight_and_release(self):
        for path in (".github/workflows/ci.yml", ".github/workflows/release.yml",
                     ".github/workflows/windows-ffmpeg-validation.yml"):
            self.assertIn("python3 scripts/test-windows-signing.py",
                          read_utf8(path))

    def test_workflow_registered_for_manual_dispatch(self):
        ci = read_utf8(".github/workflows/ci.yml")
        self.assertIn("uses: ./.github/workflows/windows-ffmpeg-validation.yml", ci)


class ProductRehearsalContracts(unittest.TestCase):
    """The ZIP rehearsal is report-only, exact-SHA bound and fully cleaned."""

    def setUp(self):
        self.mod = load()
        self.text = read_utf8(".github/workflows/windows-ffmpeg-validation.yml")
        self.groups = (
            self.mod.PRODUCT_INVENTORY_MARKERS,
            self.mod.PRODUCT_PACKAGE_MARKERS,
            self.mod.PRODUCT_NOTICE_MARKERS,
            self.mod.PRODUCT_ZIP_MARKERS,
            self.mod.RELEASE_PACKAGE_MARKERS,
            self.mod.PRODUCT_EVIDENCE_MARKERS,
            self.mod.PRODUCT_CLEANUP_MARKERS,
            self.mod.SOURCE_BUNDLE_MARKERS,
        )

    def test_new_markers_are_required_and_removal_fails_closed(self):
        for group in self.groups:
            for marker in group:
                with self.subTest(marker=marker):
                    self.assertIn(marker, self.text)
                    self.assertIn(marker, self.mod.REQUIRED_MARKERS)
                    with self.assertRaises(ValueError):
                        self.mod.validate(self.text.replace(marker, "<removed>"))

    def test_new_markers_cannot_be_commented_out(self):
        for group in self.groups:
            for marker in group:
                if self.text.count(marker) != 1:
                    continue
                with self.subTest(marker=marker):
                    line = next(line for line in self.text.splitlines() if marker in line)
                    indent = " " * (len(line) - len(line.lstrip()))
                    commented = indent + "# " + line.strip()
                    mutated = self.text.replace(line, commented, 1)
                    self.assertNotEqual(mutated, self.text)
                    with self.assertRaises(ValueError):
                        self.mod.validate(mutated)

    def test_rejects_missing_ffmpeg_notice_staging(self):
        zip_notice = 'if (!$expected.ContainsKey("ffmpeg-notice.md")) { throw "FFmpeg notice missing from product inventory" }'
        for marker in self.mod.PRODUCT_NOTICE_MARKERS + (zip_notice,):
            with self.subTest(marker=marker):
                self.assertIn(marker, self.text)
                mutated = self.text.replace(marker, "<removed>")
                self.assertNotEqual(mutated, self.text)
                with self.assertRaises(ValueError):
                    self.mod.validate(mutated)

    def test_rejects_relocated_ffmpeg_notice_staging(self):
        # Moving the whole assembling-step notice block into the earlier
        # staging step keeps every marker and both source bindings, but the
        # clean ZIP stage is no longer bound in the step that builds it.
        step = "- name: Assemble clean product ZIP payload"
        prefix, assemble = self.text.split(step, 1)
        notice_lines = [line + "\n" for line in assemble.splitlines()
                        if line.strip().startswith((
                            "$noticeSource =",
                            "if (!(Test-Path -LiteralPath $noticeSource",
                            "if ((Get-Item -LiteralPath $noticeSource)",
                            'Copy-Item -LiteralPath $noticeSource -Destination (Join-Path $clean'))]
        self.assertEqual(len(notice_lines), 4)
        for line in notice_lines:
            self.assertEqual(assemble.count(line), 1)
            assemble = assemble.replace(line, "", 1)
        mutated = prefix + step + assemble
        pdfium_copy = '          Copy-Item -LiteralPath $pdfium -Destination (Join-Path $stage "pdfium.dll") -Force\n'
        self.assertIn(pdfium_copy, mutated)
        mutated = mutated.replace(pdfium_copy, pdfium_copy + "\n" + "".join(notice_lines), 1)
        with self.assertRaisesRegex(ValueError, "assembling step"):
            self.mod.validate(mutated)

    def test_rejects_ffmpeg_notice_after_inventory_generation(self):
        append = '          $productNames += "FFMPEG-NOTICE.md"\n'
        create = '          $inventory = @{ roots = @($stage); files = @($productFiles) }\n'
        self.assertIn(append, self.text)
        self.assertIn(create, self.text)
        mutated = self.text.replace(append, "", 1).replace(create, create + append, 1)
        with self.assertRaisesRegex(ValueError, "runtime stage"):
            self.mod.validate(mutated)

    def test_rejects_release_packaging_before_zip_verification(self):
        zip_step = "      - name: Verify product ZIP entry inventory\n"
        release_step = "      - name: Exercise release packaging from exact product inventory\n"
        self.assertIn(zip_step, self.text)
        self.assertIn(release_step, self.text)
        zip_start = self.text.index(zip_step)
        release_start = self.text.index(release_step)
        release_end = self.text.index("      - name: Assemble bounded evidence manifest\n")
        release_block = self.text[release_start:release_end]
        mutated = (self.text[:zip_start] + release_block
                   + self.text[zip_start:release_start] + self.text[release_end:])
        self.assertNotEqual(mutated, self.text)
        with self.assertRaisesRegex(ValueError, "release package rehearsal must follow"):
            self.mod.validate(mutated)

    def test_bundle_outputs_match_helper_plan(self):
        result = subprocess.run(
            [sys.executable, str(ROOT / "scripts/windows-release-source-bundle.py"), "plan"],
            capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout)["outputs"],
                         list(self.mod.SOURCE_BUNDLE_OUTPUTS))

    def test_rejects_bundle_after_inventory_generation(self):
        append = '          $productNames += $sourceBundle\n'
        create = '          $inventory = @{ roots = @($stage); files = @($productFiles) }\n'
        self.assertIn(append, self.text)
        self.assertIn(create, self.text)
        mutated = self.text.replace(append, "", 1).replace(create, create + append, 1)
        with self.assertRaisesRegex(ValueError, "source/notice bundle must be built"):
            self.mod.validate(mutated)

    def test_rejects_bundle_before_notice(self):
        call = '          python3 scripts/windows-release-source-bundle.py build `\n'
        notice = '          Copy-Item -LiteralPath $noticeSource -Destination (Join-Path $stage "FFMPEG-NOTICE.md") -Force\n'
        self.assertEqual(self.text.count(call), 1)
        self.assertEqual(self.text.count(notice), 1)
        mutated = self.text.replace(call, "", 1).replace(notice, call + notice, 1)
        with self.assertRaisesRegex(ValueError, "source/notice bundle must be built"):
            self.mod.validate(mutated)

    def test_rejects_missing_zip_bundle_guard(self):
        guard = '            if (!$expected.ContainsKey($name)) { throw "source/notice bundle missing from product inventory: $name" }\n'
        self.assertEqual(self.text.count(guard), 1)
        mutated = self.text.replace(guard, "", 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_bundle_name_drift(self):
        source = '"ffmpeg-legal-notices.tar.gz",\n'
        self.assertEqual(self.text.count(source), 1)
        mutated = self.text.replace(source, '"ffmpeg-legal-notice.tar.gz",\n', 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_helper_in_product_inventory(self):
        old = '$productNames = @("Iris.exe") + @($dlls | ForEach-Object { $_.Name }) + @("pdfium.dll")'
        new = '$productNames = @("Iris.exe", "rustc.exe") + @($dlls | ForEach-Object { $_.Name }) + @("pdfium.dll")'
        mutated = self.text.replace(old, new, 1)
        self.assertNotEqual(mutated, self.text)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_tolerated_zip_hash_mismatch(self):
        old = '          if ($hash -ne $expected[$key].sha256) { throw "zip entry hash mismatch: $name" }\n'
        self.assertIn(old, self.text)
        mutated = self.text.replace(old, "          Write-Host \"ignoring zip hash mismatch\"\n", 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_zip_extraction(self):
        anchor = '          Add-Type -AssemblyName System.IO.Compression.FileSystem\n'
        self.assertIn(anchor, self.text)
        mutated = self.text.replace(
            anchor, anchor + '          Expand-Archive -LiteralPath $env:IRIS_PRODUCT_ZIP -DestinationPath $clean\n', 1)
        with self.assertRaisesRegex(ValueError, "never extracted"):
            self.mod.validate(mutated)

    def test_rejects_product_env_bound_in_earlier_step(self):
        bindings = ('$env:IRIS_PRODUCT_STAGE = $clean',
                    '$env:IRIS_PRODUCT_INVENTORY = $inventoryPath',
                    '$env:IRIS_PRODUCT_ZIP = $zipPath')
        anchor = '          "IRIS_VALIDATION_STAGE=$stage" >> $env:GITHUB_ENV\n'
        self.assertIn(anchor, self.text)
        mutated = self.text
        for binding in bindings:
            line = '          ' + binding + '\n'
            self.assertIn(line, mutated)
            mutated = mutated.replace(line, '', 1).replace(anchor, anchor + line, 1)
        self.assertNotEqual(mutated, self.text)
        # Every marker stays present and each binding is still before the call,
        # but moving them into an earlier step reintroduces the empty-env bug.
        with self.assertRaisesRegex(ValueError, "bound in the assembling step"):
            self.mod.validate(mutated)

    def test_rejects_product_env_bound_after_script(self):
        binding = '          $env:IRIS_PRODUCT_STAGE = $clean\n'
        call = '          pwsh scripts/windows-product-package.ps1\n'
        self.assertIn(binding, self.text)
        self.assertIn(call, self.text)
        # Removing the same-step binding from before the call and appending it
        # afterwards leaves every marker present but breaks the required order.
        mutated = self.text.replace(binding, "", 1).replace(call, call + binding, 1)
        self.assertNotEqual(mutated, self.text)
        with self.assertRaisesRegex(ValueError, "bound in the assembling step before"):
            self.mod.validate(mutated)

    def test_rejects_smoke_from_assembled_zip(self):
        anchor = '          if (!$equal) { throw "product zip entry inventory mismatch" }\n'
        self.assertIn(anchor, self.text)
        mutated = self.text.replace(anchor, anchor + '          & $smokeExe $corpus\n', 1)
        with self.assertRaisesRegex(ValueError, "only the staged preview smoke"):
            self.mod.validate(mutated)

    def test_rehearsal_reported_in_single_json_manifest(self):
        checks = self.mod.validate(self.text)
        self.assertTrue(checks["product_rehearsal"])
        self.assertTrue(checks["product_evidence_upload"])
        self.assertTrue(checks["no_extracted_zip_smoke"])
        self.assertEqual(checks["upload_count"], 4)
        self.assertEqual(checks["evidence_upload_count"], 1)
        self.assertEqual(checks["export_upload_count"], 3)
        self.assertTrue(checks["evidence_json_only"])

class TagOnlySigningContracts(unittest.TestCase):
    """The reusable workflow signs only for a tag caller; dispatch stays unsigned."""

    def setUp(self):
        self.mod = load()
        self.text = read_utf8(".github/workflows/windows-ffmpeg-validation.yml")

    def test_signing_markers_are_required_and_removal_fails_closed(self):
        for marker in self.mod.SIGNING_MARKERS:
            with self.subTest(marker=marker):
                self.assertIn(marker, self.text)
                self.assertIn(marker, self.mod.REQUIRED_MARKERS)
                with self.assertRaises(ValueError):
                    self.mod.validate(self.text.replace(marker, "<removed>", 1))

    def test_signing_markers_cannot_be_commented_out(self):
        marker = "[IO.File]::WriteAllBytes($pfxPath, $bytes)"
        self.assertEqual(self.text.count(marker), 1)
        mutated = self.text.replace(marker, "          # " + marker, 1)
        with self.assertRaisesRegex(ValueError, "tag-only signing marker"):
            self.mod.validate(mutated)

    def test_rejects_missing_or_default_enabled_sign_input(self):
        block = (
            "      sign_windows_release:\n"
            "        description: \"Sign the exported installer on a tag release only\"\n"
            "        required: false\n"
            "        type: boolean\n"
            "        default: false\n")
        self.assertIn(block, self.text)
        with self.assertRaisesRegex(ValueError, "sign_windows_release"):
            self.mod.validate(self.text.replace(block, "", 1))
        with self.assertRaisesRegex(ValueError, "sign_windows_release"):
            self.mod.validate(self.text.replace(block, block.replace(
                "default: false", "default: true"), 1))

    def test_rejects_missing_signing_secret_declaration(self):
        for name in self.mod.SIGN_SECRET_NAMES:
            with self.subTest(secret=name):
                lines = self.text.splitlines(keepends=True)
                start = lines.index("      " + name + ":\n")
                block = "".join(lines[start:start + 3])
                self.assertIn("required: false", block)
                with self.assertRaisesRegex(ValueError, "signing secrets"):
                    self.mod.validate(self.text.replace(block, "", 1))

    def test_rejects_ungated_provisioning(self):
        guard = "        if: ${{ inputs.sign_windows_release }}\n"
        self.assertEqual(self.text.count(guard), 1)
        with self.assertRaises(ValueError):
            self.mod.validate(self.text.replace(guard, "", 1))

    def test_rejects_ungated_packaging_secret_env(self):
        guarded = ("          IRIS_WINDOWS_SIGN_PFX_PASSWORD: ${{ inputs.sign_windows_release "
                   "&& secrets.IRIS_WINDOWS_SIGN_PFX_PASSWORD || '' }}\n")
        self.assertIn(guarded, self.text)
        mutated = self.text.replace(
            guarded, "          IRIS_WINDOWS_SIGN_PFX_PASSWORD: ${{ secrets.IRIS_WINDOWS_SIGN_PFX_PASSWORD }}\n", 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_provisioning_after_packaging(self):
        provision = "      - name: Provision Windows signing credentials\n"
        packaging = "      - name: Exercise release packaging from exact product inventory\n"
        start = self.text.index(provision)
        end = self.text.index(packaging, start)
        block = self.text[start:end]
        mutated = self.text[:start] + self.text[end:]
        insert = mutated.index("      - name: Assemble bounded evidence manifest\n")
        mutated = mutated[:insert] + block + mutated[insert:]
        with self.assertRaisesRegex(ValueError, "provisioned before"):
            self.mod.validate(mutated)

    def test_rejects_uncleaned_signing_pfx(self):
        marker = '"${IRIS_WINDOWS_SIGN_PFX:-}"'
        self.assertEqual(self.text.count(marker), 1)
        with self.assertRaises(ValueError):
            self.mod.validate(self.text.replace(marker, "", 1))

    def test_dispatch_callers_never_pass_signing_inputs_or_secrets(self):
        ci = read_utf8(".github/workflows/ci.yml")
        for token in ("sign_windows_release", "IRIS_WINDOWS_SIGN"):
            self.assertNotIn(token, ci)

    def test_private_runner_temp_pfx_and_no_values_in_public_file(self):
        self.assertIn('Join-Path $env:RUNNER_TEMP "iris-windows-signing.pfx"', self.text)
        self.assertIn("$acl.SetAccessRuleProtection($true, $false)", self.text)
        for name in ("IRIS_WINDOWS_SIGN_PFX_BASE64", "IRIS_WINDOWS_SIGN_PFX_PASSWORD",
                     "IRIS_WINDOWS_SIGN_TIMESTAMP_URL"):
            self.assertIn(name + " }}", self.text)  # reference only, never a value


class NativeEvidenceExportContracts(unittest.TestCase):
    """The gated reviewed-evidence export cannot weaken the default path."""

    def setUp(self):
        self.mod = load()
        self.text = read_utf8(".github/workflows/windows-ffmpeg-validation.yml")

    def test_expected_shape(self):
        shape = json.loads(subprocess.run(
            [sys.executable, str(ROOT / "scripts/windows-ffmpeg-validation-workflow.py"),
             "contract"], capture_output=True, text=True, check=True).stdout)
        self.assertEqual(shape["upload_count"], 3)
        self.assertEqual(shape["export_upload_count"], 2)
        self.assertEqual(shape["native_evidence_artifact_name"], "windows-native-evidence")
        self.assertEqual(shape["native_evidence_root"], "build/validation/evidence")
        self.assertIn(self.mod.NATIVE_EVIDENCE_PREPARE_MARKER, shape["required_markers"])
        self.assertEqual(sorted(shape["native_evidence_basenames"]),
                         sorted(self.mod.NATIVE_EVIDENCE_BASENAMES))

    def test_reviewed_evidence_upload_is_gated(self):
        marker = "      - name: Upload reviewed Windows native evidence\n        if: ${{ inputs.export_release_assets }}\n"
        self.assertEqual(self.text.count(marker), 1)
        mutated = self.text.replace(marker,
                                    "      - name: Upload reviewed Windows native evidence\n", 1)
        with self.assertRaises(ValueError):
            self.mod.validate(mutated)

    def test_rejects_native_bytes_in_gated_evidence(self):
        marker = "            build/validation/evidence/release-package-result.json\n"
        self.assertEqual(self.text.count(marker), 1)
        mutated = self.text.replace(marker, marker + "            target/release/Iris.exe\n", 1)
        with self.assertRaisesRegex(ValueError, "JSON evidence only"):
            self.mod.validate(mutated)

    def test_rejects_missing_reviewed_input(self):
        marker = ("            build/validation/evidence/windows-native-evidence.json\n"
                  "            build/validation/evidence/validation-inputs.json\n"
                  "            build/validation/evidence/pe-import-closure.json\n")
        self.assertEqual(self.text.count(marker), 1)
        mutated = self.text.replace(marker, marker.replace(
            "            build/validation/evidence/pe-import-closure.json\n", ""), 1)
        with self.assertRaisesRegex(ValueError, "exactly the reviewed inputs"):
            self.mod.validate(mutated)

    def test_rejects_mixed_gated_evidence_roots(self):
        marker = "            build/validation/evidence/windows-native-evidence.json\n"
        self.assertEqual(self.text.count(marker), 1)
        mutated = self.text.replace(
            marker, "            ${{ runner.temp }}/iris-release-package/windows-native-evidence.json\n", 1)
        with self.assertRaisesRegex(ValueError, "bounded evidence directory"):
            self.mod.validate(mutated)

    def test_reviewed_evidence_is_prepared_before_upload(self):
        marker = self.mod.NATIVE_EVIDENCE_PREPARE_MARKER
        self.assertEqual(self.text.count(marker), 1)
        with self.assertRaises(ValueError):
            self.mod.validate(self.text.replace(marker, "", 1))
        validate_pos = self.text.index("      - name: Assemble bounded evidence manifest\n")
        self.assertLess(self.text.index(marker), validate_pos)


if __name__ == "__main__":
    unittest.main(verbosity=2)
