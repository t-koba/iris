#!/usr/bin/env python3
"""Guard CI triggers and reusable report-only validation routes."""

import json
import re
import subprocess
from fnmatch import fnmatchcase
from pathlib import Path

root = Path(__file__).resolve().parents[1]
ci = (root / ".github/workflows/ci.yml").read_text(encoding="utf-8")
prototype = (root / ".github/workflows/windows-ffmpeg-prototype.yml").read_text(encoding="utf-8")
linux = (root / ".github/workflows/linux-ffmpeg-validation.yml").read_text(encoding="utf-8")

macos = (root / ".github/workflows/macos-runtime-validation.yml").read_text(encoding="utf-8")
media_probe = (root / ".github/workflows/windows-media-foundation-probe.yml").read_text(encoding="utf-8")
source_probe = (root / ".github/workflows/ffmpeg-source-probe.yml").read_text(encoding="utf-8")
win_validation = (root / ".github/workflows/windows-ffmpeg-validation.yml").read_text(encoding="utf-8")
parity = (root / ".github/workflows/parity-evidence.yml").read_text(encoding="utf-8")
vcpkg_bootstrap = (root / "scripts/bootstrap-pinned-vcpkg.ps1").read_text(encoding="utf-8")
vcpkg_tool_pins = json.loads((root / "scripts/vcpkg-tool-pins.json").read_text(encoding="utf-8"))
release = (root / ".github/workflows/release.yml").read_text(encoding="utf-8")
installed_smoke = (root / "scripts/windows-installed-smoke.py").read_text(encoding="utf-8")
release_macos_job = release.split("  package-macos:\n", 1)[1].split("\n  rehearse-macos-installer:\n", 1)[0]
release_macos_smoke = release.split("  rehearse-macos-installer:\n", 1)[1].split("\n  package-linux:\n", 1)[0]
fuzz_long = (root / ".github/workflows/fuzz-long.yml").read_text(encoding="utf-8")
macos_call = "uses: ./.github/workflows/macos-runtime-validation.yml"
bootstrap_timeout = (
    "Downloading https://github.com/microsoft/vcpkg-tool/releases/download/2026-10-29/vcpkg.exe "
    "-> <work>...While calling Windows API function WinHttpReceiveResponse got error "
    "0x00002EE2: The operation timed out"
)
# Capture the entire upload configuration: extra paths, globs, or a second
# uploader must not quietly turn this evidence-only route into package retention.
macos_uploads = re.findall(
    r"^      (?:- |  )uses: actions/upload-artifact@[^\n]+\n"
    r"        with:\n((?:          [^\n]*\n)+)", macos, re.MULTILINE
)


# Match the deliberately simple trigger shape without a YAML dependency. These
# examples use only literal paths and /** directory suffixes (no GitHub-only globs).
prototype_triggers = prototype.split("on:\n", 1)[1].split("\npermissions:", 1)[0]
prototype_paths = {
    "prototype/windows-ffmpeg/**", "scripts/bootstrap-pinned-vcpkg.ps1", "scripts/vcpkg-tool-pins.json",
    "scripts/test-bootstrap-pinned-vcpkg.ps1",
    ".github/workflows/windows-ffmpeg-prototype.yml",
    ".github/workflows/ci.yml", "Cargo.toml", "Cargo.lock", ".cargo/**",
    "rust-toolchain.toml", "assets/icons/iris-icon.ico", "crates/ui-shell/**",
    "crates/thumb-preview/**",
}
positive_paths = (
    "prototype/windows-ffmpeg/preview-smoke/src/main.rs", "scripts/bootstrap-pinned-vcpkg.ps1",
    "scripts/vcpkg-tool-pins.json", "scripts/test-bootstrap-pinned-vcpkg.ps1",
    ".github/workflows/windows-ffmpeg-prototype.yml", ".github/workflows/ci.yml",
    "Cargo.toml", "Cargo.lock", ".cargo/config.toml", "rust-toolchain.toml",
    "assets/icons/iris-icon.ico", "crates/ui-shell/src/main.rs",
    "crates/thumb-preview/src/lib.rs",
)
negative_paths = (
    "README.md", "docs/development.md", ".github/workflows/release.yml",
    "prototype/other/main.rs", "Cargo.toml.bak", "crates-other/main.rs",
    "crates/smb-client/src/lib.rs", "crates/backends/src/pcloud/api_client.rs",
    "scripts/test-workflow-triggers.py", "scripts/package-linux.sh",
    "packaging/windows/app.manifest", "assets/screenshots/guide.png",
)


def prototype_event_contract(event):
    block = re.search(
        rf"^  {event}:\n(.*?)(?=^  [a-z_]+:|\Z)",
        prototype_triggers, re.MULTILINE | re.DOTALL,
    )
    if not block:
        return False
    filters = re.fullmatch(
        r"    branches: \[dev\]\n    paths:\n((?:      - '[^'\n]+'\n)+)\n?",
        block[1],
    )
    if not filters:
        return False
    paths = re.findall(r"      - '([^']+)'", filters[1])
    return (
        set(paths) == prototype_paths
        and all(any(fnmatchcase(path, pattern) for pattern in paths) for path in positive_paths)
        and not any(fnmatchcase(path, pattern) for path in negative_paths for pattern in paths)
    )


def smb_diagnostic_status_contract():
    # Exercise the workflow's actual grep pattern, including token boundaries.
    trigger = re.search(
        r"if grep -Eq '([^'\n]+)' \"\$diagnostic_output\"; then", ci,
    )
    if not trigger:
        return False
    cases = {
        "returned unexpected status 0xc000000d": True,
        "SMB Ioctl returned unexpected status 0xc0000022": True,
        'Error: "SMB Ioctl returned unexpected status 0xc0000022"': True,
        "returned unexpected status 0xc000000d (STATUS_INVALID_PARAMETER)": True,
        "returned unexpected status 0xc000000d0": False,
        "returned unexpected status 0xc00000220": False,
        "returned unexpected status 0xc0000022_suffix": False,
        "returned unexpected status 0xc000000dx": False,
        "returned unexpected status 0xc0000001": False,
        "unrelated log status 0xc0000022": False,
    }
    return all(
        subprocess.run(["grep", "-Eq", trigger[1]], input=line, text=True).returncode
        == (0 if expected else 1)
        for line, expected in cases.items()
    )


main_tag_guard = """      - name: Verify tag commit belongs to main
        if: github.event_name == 'push'
        shell: bash
        run: |
          if ! git merge-base --is-ancestor "$GITHUB_SHA" refs/remotes/origin/main; then
            echo "release tags must point to a commit reachable from main" >&2
            exit 1
          fi
"""

def ci_job_block(name, workflow=ci):
    try:
        jobs_text = workflow.split("jobs:\n", 1)[1]
    except IndexError:
        return ""
    starts = list(re.finditer(rf"(?m)^  {re.escape(name)}:\n", jobs_text))
    if len(starts) != 1:
        return ""
    start = starts[0]
    following = re.search(r"(?m)^  [a-zA-Z0-9_-]+:\n", jobs_text[start.end():])
    end = start.end() + following.start() if following else len(jobs_text)
    return jobs_text[start.start():end]


def ci_job_has(name, *needles, workflow=ci):
    block = ci_job_block(name, workflow)
    return bool(block) and all(needle in block for needle in needles)


def ci_matrix_job_has(name, *needles, workflow=ci):
    return ci_job_has(name, "runs-on: ${{ matrix.os }}", *needles, workflow=workflow)


def matrix_runner_mutation_regression():
    job = "trash-path-preflight"
    block = ci_job_block(job)
    runner = "runs-on: ${{ matrix.os }}"
    if block.count(runner) != 1:
        return False
    mutated_block = block.replace(runner, "runs-on: ubuntu-latest", 1)
    mutated_workflow = ci.replace(block, mutated_block, 1)
    expected = (
        "os: [ubuntu-latest, windows-latest]",
        "cargo test -p iris-platform-integration --lib trash::exact_items::tests:: --locked",
    )
    return ci_matrix_job_has(job, *expected) and not ci_matrix_job_has(
        job, *expected, workflow=mutated_workflow
    )


def ci_step_block(step_name, job_name, workflow=ci):
    """Return the YAML text of one named step in a job, or '' if absent."""
    job = ci_job_block(job_name, workflow)
    if not job:
        return ""
    m = re.search(rf"(?m)^      - name: {re.escape(step_name)}\n", job)
    if not m:
        return ""
    following = re.search(r"(?m)^      - name: ", job[m.end():])
    end = m.end() + following.start() if following else len(job)
    return job[m.start():end]


def ci_step_blocks(job):
    """Return all top-level steps, including unnamed `run:` steps."""
    starts = [match.start() for match in re.finditer(r"(?m)^      - ", job)]
    ends = starts[1:] + [len(job)]
    return [job[start:end] for start, end in zip(starts, ends)]


def workspace_tests_unconditional(workflow=ci):
    """The main test job must run whole-workspace tests without a gate."""
    step = ci_step_block("Tests", "test", workflow)
    if "run: cargo test --workspace --locked" not in step:
        return False
    # A step-level `if:` sits at exactly eight spaces; a gated or disabled
    # Tests step can silently skip workspace tests while this contract stays green.
    if re.search(r"(?m)^        if:", step):
        return False
    # A job-level `if:` is a four-space key anywhere in the job block (YAML
    # mapping keys are unordered); gating the job makes Tests unreachable.
    return not re.search(r"(?m)^    if:", ci_job_block("test", workflow))


def workspace_tests_mutation_regression():
    """Prove the workspace-tests guard rejects a disabled Tests step."""
    step = ci_step_block("Tests", "test")
    if not step:
        return False
    disabled = step.replace(
        "      - name: Tests\n", "      - name: Tests\n        if: false\n", 1
    )
    mutated = ci.replace(step, disabled, 1)
    return workspace_tests_unconditional() and not workspace_tests_unconditional(
        workflow=mutated
    )


def workspace_tests_job_gate_mutation_regression():
    """Prove the guard rejects a job gate even when `if:` follows the steps."""
    block = ci_job_block("test")
    if not block:
        return False
    gated = block.rstrip("\n") + "\n    if: false\n"
    mutated = ci.replace(block, gated, 1)
    return workspace_tests_unconditional() and not workspace_tests_unconditional(
        workflow=mutated
    )


def fuzz_long_uses_asan_compatible_target():
    step = re.search(
        r"^      - name: Run long fuzz target\n(?P<body>(?:        [^\n]*\n)+)",
        fuzz_long, re.MULTILINE,
    )
    return bool(
        step
        and "IRIS_FUZZ_TARGET: x86_64-unknown-linux-gnu" in step["body"]
        and "FUZZ_MAX_TOTAL_TIME=3600 ./scripts/fuzz-target.sh" in step["body"]
    )


def workflow_step(workflow, name):
    """Return one named step of these single-job validation workflows."""
    start_marker = f"      - name: {name}\n"
    start = workflow.find(start_marker)
    if start < 0:
        return ""
    following = workflow.find("      - name: ", start + len(start_marker))
    return workflow[start:] if following < 0 else workflow[start:following]


def run_line(command):
    """Block-scalar and inline `run:` forms of one exact command line."""
    return (f"          {command}\n", f"        run: {command}\n")


def has_run_line(block, command):
    return any(candidate in block for candidate in run_line(command))


def in_order(block, *commands):
    positions = []
    for command in commands:
        found = [block.find(candidate) for candidate in run_line(command) if candidate in block]
        positions.append(min(found) if found else -1)
    return all(position >= 0 for position in positions) and positions == sorted(positions)


def audit_commands(workflow):
    commands = []
    for line in workflow.splitlines():
        if "scripts/release-audit.py" not in line:
            continue
        command = line.strip().removeprefix("run: ")
        if command.startswith("if "):
            command = command[3:]
        if command.endswith("; then"):
            command = command.removesuffix("; then")
        commands.append(command)
    return commands


installer_verify = ("python3 scripts/macos-installer-trust.py verify --pkg dist/macos/Iris-macos.pkg "
                    "--output audit/macos-installer-trust.json")
installer_check = ("python3 scripts/macos-installer-trust.py check --pkg dist/release/Iris-macos.pkg "
                   "--evidence audit/macos/macos-installer-trust.json")


macos_generate = (
    "python3 scripts/posix-native-evidence.py generate --platform macos --stage dist/macos "
    "--mapping packaging/native-evidence/macos-mapping.json "
    "--output audit/native-evidence/macos-product.json "
    "--report audit/native-evidence/macos-product-review.json"
)
macos_product_audit = (
    "python3 scripts/release-audit.py macos --output audit/macos-product.json "
    "--native-evidence audit/native-evidence/macos-product.json --require-native-evidence"
)
macos_baseline_audit = "python3 scripts/release-audit.py macos --output audit/macos.json"
linux_generate = (
    "python3 scripts/posix-native-evidence.py generate --platform linux --stage dist/linux "
    "--mapping packaging/native-evidence/linux-mapping.json "
    "--output audit/native-evidence/linux.json "
    "--report audit/native-evidence/linux-review.json"
)
linux_audit = (
    "python3 scripts/release-audit.py linux --output audit/linux-native-closure.json "
    "--native-evidence audit/native-evidence/linux.json --require-native-evidence"
)
macos_policy_report = (
    "python3 scripts/release-policy-report.py audit/macos-product.json "
    "--output audit/release-policy-macos.json"
)
linux_policy_report = (
    "python3 scripts/release-policy-report.py audit/linux-native-closure.json "
    "--output audit/release-policy-linux.json "
    '--expect-blocker "Linux PDFium: verified provenance-check attestation required"'
)
macos_policy_step = workflow_step(macos, "Validate macos product audit against release policy")
linux_policy_step = workflow_step(
    linux, "Validate Linux audit against release policy (expected PDFium denial)")
driver_source = (root / "scripts/release-policy-report.py").read_text(encoding="utf-8")
build_step = "Build verified FFmpeg and package default product locally"
evidence_step = "Generate reviewed native evidence from pristine Linux package stage"
audit_step = "Audit full staged Linux native closure (report only)"
smoke_step = "Generate built-in codec clip and smoke AppDir"
macos_product_step = workflow_step(macos, "Audit pinned production package")
macos_baseline_step = workflow_step(macos, "Audit report-only Homebrew baseline")
ci_triggers = ci.split("on:\n", 1)[1].split("\nconcurrency:", 1)[0]
pdfium_candidate_step = ci_step_block(
    "Verify date-later PDFium candidate under the production gate", "test"
)
pdfium_candidate_gate = (
    "        if: matrix.os == 'ubuntu-latest' && github.event_name == 'workflow_dispatch' "
    "&& inputs.validate_pdfium_candidate\n"
)
linux_upload = """        with:
          name: linux-runtime-audit
          if-no-files-found: error
          path: |
            audit/*.json
            audit/release-policy-linux.json
            audit/native-evidence/linux.json
            audit/native-evidence/linux-review.json
"""
audit_bounds = (
    "IRIS_RELEASE_AUDIT_MAX_REPORT_BYTES: ${{ vars.IRIS_RELEASE_AUDIT_MAX_REPORT_BYTES || 2097152 }}",
    "IRIS_RELEASE_AUDIT_MAX_COMMAND_BYTES: ${{ vars.IRIS_RELEASE_AUDIT_MAX_COMMAND_BYTES || 32768 }}",
    "IRIS_RELEASE_AUDIT_MAX_TEXT_FILE_BYTES: ${{ vars.IRIS_RELEASE_AUDIT_MAX_TEXT_FILE_BYTES || 131072 }}",
    "IRIS_RELEASE_AUDIT_MAX_METADATA_BYTES: ${{ vars.IRIS_RELEASE_AUDIT_MAX_METADATA_BYTES || 8388608 }}",
    "IRIS_RELEASE_AUDIT_MAX_CARGO_PACKAGES: ${{ vars.IRIS_RELEASE_AUDIT_MAX_CARGO_PACKAGES || 1024 }}",
    "IRIS_RELEASE_AUDIT_MAX_NATIVE_FILES: ${{ vars.IRIS_RELEASE_AUDIT_MAX_NATIVE_FILES || 256 }}",
    "IRIS_RELEASE_AUDIT_COMMAND_SECONDS: ${{ vars.IRIS_RELEASE_AUDIT_COMMAND_SECONDS || 30 }}",
)


def macos_workspace_ffmpeg_contract():
    """Workspace checks must bind to the production FFmpeg prefix, not Homebrew."""
    install = ci_step_block("Install system dependencies (macOS)", "test")
    prepare_name = "Prepare pinned FFmpeg 8.1.3 for macOS workspace checks"
    prepare = ci_step_block(prepare_name, "test")
    cleanup_name = "Remove pinned macOS FFmpeg workspace runtime"
    cleanup = ci_step_block(cleanup_name, "test")
    job = ci_job_block("test")
    steps = (
        prepare_name,
        "Format",
        "Clippy",
        "Tests",
        "UI shell integration smoke",
        "Thumb preview RAW smoke",
        "Default-feature preview corpus correctness and bounded latency smoke",
        cleanup_name,
    )
    positions = [job.find(f"      - name: {name}\n") for name in steps]
    prepare_commands = (
        'work="$RUNNER_TEMP/iris-macos-ffmpeg-ci"',
        'mkdir -p "$work"',
        'prefix="$work/prefix"',
        'python3 scripts/macos-ffmpeg.py prepare "$prefix"',
        "printf 'FFMPEG_DIR=%s\\n' \"$prefix\"",
        "printf 'PKG_CONFIG_PATH=%s/lib/pkgconfig\\n' \"$prefix\"",
        "printf 'PKG_CONFIG_LIBDIR=%s/lib/pkgconfig\\n' \"$prefix\"",
        "printf 'DYLD_LIBRARY_PATH=%s/lib\\n' \"$prefix\"",
    )

    return (
        "brew install pkg-config gnupg nasm cmake" in install
        and "brew install ffmpeg" not in install
        and all(command in prepare for command in prepare_commands)
        and '} >> "$GITHUB_ENV"' in prepare
        and "if: always() && matrix.os == 'macos-latest'" in cleanup
        and 'run: rm -rf "$RUNNER_TEMP/iris-macos-ffmpeg-ci"' in cleanup
        and all(position >= 0 for position in positions)
        and positions == sorted(positions)
    )


def release_actions_are_pinned():
    """External release actions must be commit SHAs annotated with their ref."""
    uses_lines = [line for line in release.splitlines() if "uses:" in line]
    if not uses_lines:
        return False
    external = 0
    for line in uses_lines:
        m = re.fullmatch(
            r"\s+(?:- )?uses: (?P<ref>[^\s#]+)(?: # (?P<comment>[^\s#]+))?\s*", line
        )
        if not m:
            return False
        ref, comment = m.group("ref"), m.group("comment")
        if ref.startswith("./"):
            # Local reusable workflow has no external ref to pin.
            continue
        external += 1
        if not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+@[0-9a-f]{40}", ref):
            return False
        if not re.fullmatch(r"(?:v[0-9]+(?:\.[0-9]+)*|master|main)", comment or ""):
            return False
    return external > 0


def linux_pristine_stage_order():
    names = re.findall(r"(?m)^      - name: ([^\n]+)$", linux)
    if not all(name in names for name in (build_step, evidence_step, audit_step, smoke_step)):
        return False
    build, evidence, audit, smoke = (
        names.index(name) for name in (build_step, evidence_step, audit_step, smoke_step)
    )
    return (
        evidence == build + 1
        and audit == evidence + 1
        and smoke > audit
        and linux.index('cp "$CARGO_TARGET_DIR/release/examples/') > linux.index(
            f"      - name: {audit_step}\n"
        )
    )


def windows_vcpkg_ninja_contract():
    setup = "ilammy/msvc-dev-cmd"
    restore = "./.github/actions/restore-runner-ninja"
    for job, workflow in (("validate", win_validation), ("prototype", prototype), ("parity-windows", parity)):
        uses = re.findall(r"(?m)^ {6}(?:- |  )uses: ([^\s#]+)", ci_job_block(job, workflow))
        actions = [ref.split("@", 1)[0] for ref in uses]
        if [action for action in actions if action in (setup, restore)] != [setup, restore]:
            return False
    action_path = root / restore / "action.yml"
    if not action_path.is_file():
        return False
    action = action_path.read_text(encoding="utf-8")
    markers = (
        "using: composite",
        "shell: pwsh",
        r"$bin = 'C:\ProgramData\chocolatey\bin'",
        "$ninja = Join-Path $bin 'ninja.exe'",
        "$minimum = [version]'1.13.2'",
        "--version",
        "$LASTEXITCODE -ne 0",
        "[version]::TryParse($version, [ref]$parsed)",
        "$parsed -lt $minimum",
        "Add-Content -LiteralPath $env:GITHUB_PATH -Value $bin -Encoding utf8",
    )
    return all(marker in action for marker in markers) and action.index(
        "$parsed -lt $minimum"
    ) < action.index("Add-Content -LiteralPath $env:GITHUB_PATH")


def windows_vcpkg_bootstrap_workflow_contract():
    helper = "./scripts/bootstrap-pinned-vcpkg.ps1"
    cases = (
        ("parity-windows", parity, "PARITY"),
        ("validate", win_validation, "VALIDATION"),
        ("prototype", prototype, "PROTOTYPE"),
    )
    for job, workflow, route in cases:
        command = f"{helper} -Root $env:IRIS_{route}_VCPKG_ROOT"
        steps = ["Checkout pinned vcpkg source"]
        if job == "prototype":
            command += " -Retries $retryText -RetryDelaySeconds $delayText"
            build = "Pinned FFmpeg source and toolchain gate"
        else:
            steps.append("Assert pinned vcpkg HEAD and baseline port")
            build = "Install FFmpeg via pinned vcpkg with verified overlay"
        steps.extend(("Bootstrap pinned vcpkg", "Set up MSVC developer environment (x64)", build))
        block = ci_job_block(job, workflow)
        step = ci_step_block("Bootstrap pinned vcpkg", job, workflow)
        positions = [block.find(f"      - name: {name}\n") for name in steps]
        if (min(positions) < 0 or positions != sorted(positions)
                or block.count(helper) != 1 or "bootstrap-vcpkg.bat" in block
                or "        shell: pwsh\n" not in step or "        if:" in step
                or not has_run_line(step, command)):
            return False
    return True


def windows_vcpkg_runner_reuse_contract():
    # Runner reuse and release download must verify bytes before vcpkg.exe runs.
    candidate_gate = """    $candidate = Join-Path $runnerRoot 'vcpkg.exe'
    Assert-PinnedToolBytes $candidate
    Get-PinnedToolVersion $candidate | Out-Null
    $runnerExe = $candidate
} catch {"""
    return (
        "$metadataPath = 'scripts/vcpkg-tool-metadata.txt'" in vcpkg_bootstrap
        and "$toolPinPath = Join-Path $PSScriptRoot 'vcpkg-tool-pins.json'" in vcpkg_bootstrap
        and "$pinnedMetadataHash = (Get-FileHash -LiteralPath $pinnedMetadata -Algorithm SHA256).Hash"
        in vcpkg_bootstrap
        and "function Assert-PinnedToolBytes([string]$Executable)" in vcpkg_bootstrap
        and "$hash = (Get-FileHash -LiteralPath $Executable -Algorithm SHA256).Hash" in vcpkg_bootstrap
        and "if ($hash -ine $expectedExeHash)" in vcpkg_bootstrap
        and "$file.Length -ne $expectedExeBytes" in vcpkg_bootstrap
        and candidate_gate in vcpkg_bootstrap
        and "if ($runnerExe) {\n    Copy-Item -LiteralPath $runnerExe -Destination $exe -Force" in vcpkg_bootstrap
        and vcpkg_bootstrap.count("$runnerExe =") == 2
        and vcpkg_bootstrap.count("Copy-Item") == 1
        and "$releaseAsset = [uri]$toolPin.release_asset" in vcpkg_bootstrap
        and "Invoke-WebRequest -Uri $releaseAsset.AbsoluteUri -OutFile $downloadPath -TimeoutSec 120" in vcpkg_bootstrap
        and "                Assert-PinnedToolBytes $downloadPath\n                Move-Item -LiteralPath $downloadPath -Destination $exe -Force" in vcpkg_bootstrap
        and "function Test-DownloadTimeout([System.Exception]$Exception)" in vcpkg_bootstrap
        and "$Exception.Status -eq [System.Net.WebExceptionStatus]::Timeout" in vcpkg_bootstrap
        and "$Exception -is [System.Threading.Tasks.TaskCanceledException]" in vcpkg_bootstrap
        and "Test-DownloadTimeout $_.Exception" in vcpkg_bootstrap
        and "bootstrap-vcpkg.bat" not in vcpkg_bootstrap
        and "Assert-PinnedToolBytes $exe\nWrite-Host (Get-PinnedToolVersion $exe)\n" in vcpkg_bootstrap
        and "    $output = & $Executable version --disable-metrics\n    if ($LASTEXITCODE -ne 0) { throw "
        in vcpkg_bootstrap
        and vcpkg_tool_pins == {
            "release_tag": "2026-10-29",
            "release_asset": "https://github.com/microsoft/vcpkg-tool/releases/download/2026-10-29/vcpkg.exe",
            "attestation": "https://api.github.com/repos/microsoft/vcpkg-tool/attestations/sha256:191ee64b0887af80aad3eff6c5e888ab733d3ef2182885ed4747b4574c201834",
            "windows_x64": {
                "asset": "vcpkg.exe",
                "bytes": 6836024,
                "sha256": "191ee64b0887af80aad3eff6c5e888ab733d3ef2182885ed4747b4574c201834",
            },
        }
    )


def windows_vcpkg_version_contract():
    # Exercise the helper's actual banner pattern with the pinned date.
    match = re.search(r'\$versions\[0\] -cnotmatch "([^"\n]+)"\) \{\n *throw ', vcpkg_bootstrap)
    banner = "vcpkg package management program version "
    if not match or f"$banner = '{banner}'" not in vcpkg_bootstrap:
        return False
    tag = "2026-10-29"
    pattern = (match[1].replace("$banner", re.escape(banner))
               .replace("$([regex]::Escape($tag))", re.escape(tag)).replace(r"\z", r"\Z"))
    cases = {
        banner + tag: True,
        banner + tag + "-139f2e53438b1529e178f6295bc563f4e0de734f": True,
        banner + tag + "-0123456789abcdef0123456789abcdef01234567": True,
        banner + tag + "-0bd8ac7456": False,
        banner + tag + "-0BD8AC7456": False,
        banner + tag + "-unknownhash": False,
        banner + tag + "-0123456789abcdef0123456789abcdef0123456": False,
        banner + tag + "-0123456789abcdef0123456789abcdef012345678": False,
        banner + "2026-10-28-139f2e53438b1529e178f6295bc563f4e0de734f": False,
        banner + tag + "0": False,
        banner + "2026-10-28 (expected " + tag + ")": False,
        "metadata release: " + tag: False,
    }
    return all(bool(re.search(pattern, line)) == expected for line, expected in cases.items())


def windows_vcpkg_timeout_contract():
    patterns = re.search(
        r"\$Exception\.Message -match '([^']+)' -and\n"
        r" +\$Exception\.Message -match '([^']+)'",
        vcpkg_bootstrap,
    )
    cases = {
        bootstrap_timeout: True,
        "Downloading https://example.invalid/vcpkg.exe failed with HTTP 618": False,
        bootstrap_timeout.replace("WinHttpReceiveResponse", "WinHttpSendRequest"): False,
    }
    return (
        "[string]$Retries = '0'" in vcpkg_bootstrap
        and "function Test-DownloadTimeout([System.Exception]$Exception)" in vcpkg_bootstrap
        and "[System.Net.WebExceptionStatus]::Timeout" in vcpkg_bootstrap
        and "[System.Threading.Tasks.TaskCanceledException]" in vcpkg_bootstrap
        and "Test-DownloadTimeout $_.Exception" in vcpkg_bootstrap
        and re.search(r"if \(!\$downloadTimeout -or \$attempt -ge \$retryCount\) \{\s+throw ", vcpkg_bootstrap)
        and "Start-Sleep -Seconds $retryDelay" in vcpkg_bootstrap
        and patterns is not None
        and all(all(re.search(pattern, line) for pattern in patterns.groups()) == expected
                for line, expected in cases.items())
    )


def windows_path_regression_contract():
    """Windows-only path tests must be named and executed exactly once in CI."""
    path_test = "normalize::normalize_tests::normalize_local_path_uses_the_native_separator -- --exact"
    drive_test = "runtime::directory::tests::local_breadcrumbs_start_at_the_drive -- --exact"
    root_test = "runtime::directory::tests::local_breadcrumbs_merges_root_into_the_drive_crumb -- --exact"
    normalize_source = (root / "crates/path-service/src/normalize.rs").read_text(encoding="utf-8")
    directory_source = (root / "crates/ui-shell/src/runtime/directory.rs").read_text(encoding="utf-8")
    job = ci_job_block("windows-minimal", workflow=ci)
    ui_test = "cargo test -p iris-ui-shell --lib --no-default-features --features minimal --locked "
    commands = (
        "cargo test -p iris-path-service --lib --locked " + path_test,
        ui_test + drive_test,
        ui_test + root_test,
    )
    steps = ci_step_blocks(job)
    for command in commands:
        if job.count(command) != 1:
            return False
        step = next((step for step in steps if command in step), "")
        _, shell, body = step.partition("\n        shell: bash\n")
        if not shell or not in_order(
            body,
            "status=0",
            f"output=$({command} 2>&1) || status=$?",
            'test "$status" -eq 0',
            'grep -Fq \'1 passed; 0 failed\' <<< "$output"',
        ):
            return False
    return (
        "runs-on: windows-latest" in job
        and normalize_source.count("fn normalize_local_path_uses_the_native_separator()") == 2
        and normalize_source.count("#[cfg(windows)]") >= 1
        and normalize_source.count("#[cfg(unix)]") >= 1
        and directory_source.count("fn local_breadcrumbs_start_at_the_drive()") == 1
        and directory_source.count("fn local_breadcrumbs_merges_root_into_the_drive_crumb()") == 1
        and directory_source.count("#[cfg(windows)]") >= 2
    )


def windows_localfs_move_probes_contract():
    """Windows CI targets LocalFS pin lifecycle, executor failures, and handle regressions."""
    job = ci_job_block("windows-minimal")
    adapter = ci_step_block("Windows LocalFS adapter lifecycle regressions", "windows-minimal")
    handle = ci_step_block("Windows LocalFS handle probes", "windows-minimal")
    refusal = ci_step_block("Windows LocalFS Move refusal regression", "windows-minimal")
    pinned = ci_step_block("Windows LocalFS pinned Move lifecycle regression", "windows-minimal")
    stable_id = ci_step_block("Windows LocalFS stable-ID rename regression", "windows-minimal")
    handle_source = (root / "crates/backends/src/localfs/windows_handle_tests.rs").read_text(
        encoding="utf-8"
    )
    adapter_source = (root / "crates/backends/src/localfs/adapter.rs").read_text(encoding="utf-8")
    executor_source = (root / "crates/transfer/src/executor.rs").read_text(encoding="utf-8")
    lifecycle_test = "async fn move_source_pin_captures_contextless_identity_through_lifecycle()"
    success_test = re.search(
        r"#\[cfg\(windows\)\]\s*#\[tokio::test\]\s*"
        r"async fn localfs_pinned_move_success_deletes_only_the_pinned_source\(",
        executor_source,
    )
    conflict_test = re.search(
        r"#\[cfg\(windows\)\]\s*#\[tokio::test\]\s*"
        r"async fn localfs_pinned_move_conflict_keeps_source_and_releases_pin\(",
        executor_source,
    )
    mid_copy_failure_test = re.search(
        r"#\[cfg\(windows\)\]\s*#\[tokio::test\]\s*"
        r"async fn localfs_pinned_move_mid_copy_source_read_failure_aborts\(",
        executor_source,
    )
    return (
        'run: "cargo test -p iris-backends --lib --locked localfs::adapter::tests:: -- --show-output"' in adapter
        and 'run: "cargo test -p iris-backends --lib --locked localfs::windows_handle_tests:: -- --show-output"' in handle
        and 'run: "cargo test -p iris-transfer --lib --locked localfs_move_is_refused_before_copy_and_source_removal -- --show-output"' in refusal
        and 'run: "cargo test -p iris-transfer --lib --locked localfs_pinned_move_ -- --show-output"' in pinned
        and 'run: "cargo test -p iris-backends --lib --locked localfs::stable_id::tests::stable_id_survives_rename_and_distinguishes_files -- --exact --show-output"' in stable_id
        and 0
        <= job.find("Windows LocalFS Move refusal regression")
        < job.find("Windows LocalFS pinned Move lifecycle regression")
        < job.find("Windows LocalFS stable-ID rename regression")
        and handle_source.count(lifecycle_test) == 1
        and lifecycle_test not in adapter_source
        and "move source identity changed" in handle_source
        and executor_source.count("struct LocalFsPinMoveAdapter") == 1
        and "can_pin_move_source: true" in executor_source
        and "..self.inner.capabilities()" in executor_source
        and "self.inner.pin_move_source(source).await" in executor_source
        and "self.inner.delete_pinned_move_source(source).await" in executor_source
        and "self.inner.release_move_source_pin(source).await" in executor_source
        and success_test is not None
        and conflict_test is not None
        and mid_copy_failure_test is not None
    )


def windows_sftp_agent_contract():
    """Windows CI runs both native named-pipe tests that its exact filters name."""
    authentication = ci_step_block("Windows SFTP named-pipe authentication", "windows-minimal")
    bounded = ci_step_block("Windows SFTP named-pipe bounded connection", "windows-minimal")
    source = (root / "crates/remote-transport/src/sftp.rs").read_text(encoding="utf-8")
    auth_test = re.search(
        r"#\[cfg\(windows\)\]\s*#\[tokio::test\]\s*"
        r"async fn agent_authenticates_over_loopback_with_synthetic_named_pipe_agent\(",
        source,
    )
    busy_test = re.search(
        r"#\[cfg\(windows\)\]\s*#\[tokio::test\]\s*"
        r"async fn named_pipe_busy_connect_stays_bounded\(",
        source,
    )
    return (
        'run: "cargo test -p iris-remote-transport --lib --locked '
        'sftp::tests::agent_authenticates_over_loopback_with_synthetic_named_pipe_agent '
        '-- --exact --show-output"' in authentication
        and 'run: "cargo test -p iris-remote-transport --lib --locked '
        'sftp::tests::named_pipe_busy_connect_stays_bounded -- --exact --show-output"' in bounded
        and auth_test is not None
        and busy_test is not None
    )


def source_safety_scan_contract(workflow=ci):
    """Run the existing bounded source-safety scan as the second actual step."""
    job = ci_job_block("workflow-contracts", workflow)
    steps = ci_step_blocks(job)
    scanner_command = "python3 scripts/check-unsafe-rust.py"
    scanner = (root / "scripts/check-unsafe-rust.py").read_text(encoding="utf-8")
    checkout = "      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7"
    source_step = "      - name: Source safety policy\n"
    actionlint_step = "      - name: Install pinned actionlint 1.7.12"
    scanner_run = re.search(r"(?m)^        run: (.*)$", steps[1]) if len(steps) >= 2 else None
    return (
        len(steps) >= 2
        and steps[0].startswith(checkout)
        and steps[1].startswith(source_step)
        and scanner_run is not None
        and scanner_run.group(1) == scanner_command
        and not re.search(r"(?m)^        if:", steps[1])
        and not re.search(r"(?m)^    if:", job)
        and job.count(scanner_command) == 1
        and workflow.count(scanner_command) == 1
        and job.find(source_step) < job.find(actionlint_step)
        and "MAX_UNSAFE_TOKENS = 131" in scanner
    )


def source_safety_scan_mutation_regression():
    """Reject skipped or relocated scans and a step that only prints the command."""
    source_header = "      - name: Source safety policy\n"
    unnamed_predecessor = ci.replace(
        source_header,
        "      - run: echo inserted before source scan\n" + source_header,
        1,
    )

    source_step = ci_step_block("Source safety policy", "workflow-contracts")
    scanner_command = "python3 scripts/check-unsafe-rust.py"
    scanner_run = "        run: " + scanner_command
    if source_step.count(scanner_run) != 1:
        return False
    skipped_source = source_step.replace(scanner_command, "printf 'skip scan'", 1)
    relocated = ci.replace(source_step, skipped_source, 1)
    actionlint_step = ci_step_block("Install pinned actionlint 1.7.12", "workflow-contracts")
    actionlint_start = "          set -euo pipefail\n"
    if actionlint_step.count(actionlint_start) != 1:
        return False
    relocated_actionlint = actionlint_step.replace(
        actionlint_start,
        actionlint_start + "          " + scanner_command + "\n",
        1,
    )
    relocated = relocated.replace(actionlint_step, relocated_actionlint, 1)
    printed_only = source_step.replace(
        scanner_run,
        "        run: echo " + scanner_command,
        1,
    )
    printed_only_workflow = ci.replace(source_step, printed_only, 1)
    return (
        not source_safety_scan_contract(unnamed_predecessor)
        and not source_safety_scan_contract(relocated)
        and not source_safety_scan_contract(printed_only_workflow)
    )


def pinned_actionlint_contract():
    """The workflow-contracts job pins actionlint and diffs a sorted baseline."""
    job = ci_job_block("workflow-contracts")
    install = ci_step_block("Install pinned actionlint 1.7.12", "workflow-contracts")
    lint = ci_step_block("Validate workflows with actionlint", "workflow-contracts")
    compare = ci_step_block("Compare actionlint findings with baseline", "workflow-contracts")
    upload = ci_step_block("Upload actionlint findings on baseline mismatch", "workflow-contracts")
    if not all((job, install, lint, compare, upload)):
        return False
    markers = (
        "      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7\n",
        "      - name: Install pinned actionlint 1.7.12\n",
        "      - name: Validate workflows with actionlint\n",
        "      - name: Compare actionlint findings with baseline\n",
        "      - name: Upload actionlint findings on baseline mismatch\n",
    )
    positions = [job.find(marker) for marker in markers]
    if any(position < 0 for position in positions) or positions != sorted(positions):
        return False
    checksums_sha256 = "433028cf0ba3c42163ea1a668dedce30fcdbe84fe912b1a5e288c006eab8a4f5"
    tarball_sha256 = "8aca8db96f1b94770f1b0d72b6dddcb1ebb8123cb3712530b08cc387b349a3d8"
    tarball = "actionlint_1.7.12_linux_amd64.tar.gz"
    return (
        "releases/download/v1.7.12" in install
        and "actionlint_1.7.12_checksums.txt" in install
        and tarball in install
        and checksums_sha256 in install
        and tarball_sha256 in install
        and f"{tarball_sha256}  {tarball}" in install
        and "sha256sum -c -" in install
        and '"1.7.12"' in install
        and '"installed by downloading from release page"' in install
        and "-version" in install
        and "-shellcheck= -pyflakes=" in lint
        and "-format '{{range $err := .}}{{json $err}}{{end}}'" in lint
        and '> "$RUNNER_TEMP/actionlint-findings.jsonl" || status=$?' in lint
        and ".github/workflows" not in lint
        and "status >= 2" in lint
        and "-ignore" not in job
        and ".github/actionlint-baseline.jsonl" in compare
        and compare.count("LC_ALL=C sort ") == 2
        and 'diff -u "$RUNNER_TEMP/actionlint-baseline.sorted.jsonl" "$RUNNER_TEMP/actionlint-findings.sorted.jsonl"' in compare
        and "uses: actions/upload-artifact@ea165f8d65b6e75b540449e92b4886f43607fa02 # v4\n" in upload
        and "if: failure()\n" in upload
        and "name: actionlint-findings\n" in upload
        and "path: ${{ runner.temp }}/actionlint-findings.jsonl\n" in upload
    )


parity_rehearsal_call = """  parity-rehearsal:
    if: github.event_name == 'workflow_dispatch'
    permissions:
      contents: read
    uses: ./.github/workflows/parity-evidence.yml
    with:
      source_sha: ${{ github.sha }}
"""
parity_gate_command = (
    'python3 scripts/release-parity.py --repo . --expected-sha "$GITHUB_SHA" '
    "audit/parity/linux.json audit/parity/macos.json audit/parity/windows.json"
)
parity_dispatch_if = "    if: github.event_name == 'workflow_dispatch'\n"
parity_publish_tokens = re.compile(
    r"publish|\btag\b|refs/tags|gh[- ]release|release\.yml|"
    r"workflow[-_]dispatch|repository[-_]dispatch|dispatches|workflow run|"
    r"(?:contents|actions): write", re.IGNORECASE,
)


def parity_rehearsal_contract():
    """Dispatch-only rehearsal reuses the producer and runs the release gate."""
    caller = ci_job_block("parity-rehearsal")
    gate = ci_job_block("parity-rehearsal-gate")
    if not (caller and gate) or caller.rstrip("\n") != parity_rehearsal_call.rstrip("\n"):
        return False
    if not (root / ".github/workflows/parity-evidence.yml").is_file():
        return False
    if re.findall(r"(?m)^    if: (.*)$", gate) != ["github.event_name == 'workflow_dispatch'"]:
        return False
    if (
        "    needs: parity-rehearsal\n" not in gate
        or "    permissions:\n      contents: read\n" not in gate
        or "      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7\n        with:\n          ref: ${{ github.sha }}\n"
        "          persist-credentials: false\n" not in gate
        or "      - uses: actions/setup-python@ece7cb06caefa5fff74198d8649806c4678c61a1 # v6\n"
        "        with:\n          python-version: '3.13'\n" not in gate
        or "          pattern: parity-*\n          merge-multiple: true\n"
        "          path: audit/parity\n" not in gate
        or f"          {parity_gate_command} > audit/parity/verifier.txt 2>&1 || status=$?\n" not in gate
        or gate.count("--expected-sha") != 1
    ):
        return False
    verifier = ci_step_block("Retain parity verifier evidence", "parity-rehearsal-gate")
    if not all(needle in verifier for needle in (
        "        if: always()\n",
        "          name: parity-verifier\n",
        "          path: audit/parity/verifier.txt\n",
        "          if-no-files-found: error\n",
    )):
        return False
    return not parity_publish_tokens.search(
        (caller + gate).replace(parity_dispatch_if, "")
    )


def parity_opt3_diagnostic_contract():
    """A failed published-head parity gate gets isolated, Linux-only diagnostics."""
    job = ci_job_block("parity-opt3-diagnostic")
    return (
        "if: ${{ failure() && needs.parity-rehearsal-gate.result == 'failure' && github.ref == 'refs/heads/mizu' }}\n" in job
        and "needs: parity-rehearsal-gate\n" in job
        and "uses: ./.github/workflows/parity-evidence.yml\n" in job
        and "source_sha: ${{ github.sha }}\n" in job
        and "linux_opt_level_3_diagnostic: true\n" in job
        and "name: opt3-parity-linux\n" in parity
        and "opt3-parity-linux" not in ci_job_block("parity-rehearsal-gate")
        and parity_rehearsal_call.rstrip("\n") == ci_job_block("parity-rehearsal").rstrip("\n")
    )


def release_verification_contract():
    """Dispatch and v-tag pushes share one read-only assembled release gate."""
    parity_call = ci_job_block("parity-evidence", release)
    verify = ci_job_block("verify-release", release)
    publish = ci_job_block("publish", release)
    assets = ci_step_block("Download staged release assets", "verify-release", release)
    inventory = ci_step_block("Verify complete release set", "verify-release", release)
    return (
        'on:\n  workflow_dispatch:\n  push:\n    tags:\n      - "v*"\n\n'
        'permissions:\n  contents: read\n' in release
        and "    needs: release-preflight\n    permissions:\n      contents: read\n"
            "    uses: ./.github/workflows/parity-evidence.yml\n    with:\n"
            "      source_sha: ${{ needs.release-preflight.outputs.source_sha }}\n" in parity_call
        and "    needs: [release-preflight, package-macos, rehearse-macos-installer, "
            "package-linux, package-windows, rehearse-windows-portable, parity-evidence]\n" in verify
        and "    permissions:\n      contents: read\n    steps:\n" in verify
        and not re.search(r"(?m)^    (?:if|continue-on-error):|^        continue-on-error:", parity_call + verify)
        and not any(token in verify for token in ("upload-artifact", "action-gh-release", "GITHUB_REF"))
        and "          IRIS_RELEASE_VERSION: ${{ needs.release-preflight.outputs.version }}\n" in inventory
        and "          DEB_ARCH: ${{ needs.package-linux.outputs.deb-arch }}\n" in inventory
        and "    if: github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v')\n"
            "    needs: [release-preflight, verify-release]\n" in publish
        and "    permissions:\n      contents: write\n    steps:\n" in publish
        and re.findall(r"(?m)^ {2,6}[\w-]+: write[^\S\n]*$", release) == ["      contents: write"]
        and assets and assets == ci_step_block("Download staged release assets", "publish", release)
        and re.findall(r"(?m)^      - (.*)$", publish) == [
            "name: Download staged release assets", "name: Write mode-specific release notes",
            "name: Publish complete release",
        ]
    )


windows_export_caller = """  windows-release-export-rehearsal:
    if: github.event_name == 'workflow_dispatch' && inputs.windows_release_rehearsal
    permissions:
      contents: read
      attestations: read
    uses: ./.github/workflows/windows-ffmpeg-validation.yml
    with:
      export_release_assets: true
"""
windows_export_checkout = """      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7
        with:
          ref: ${{ github.sha }}
          persist-credentials: false
"""
windows_export_assets_download = """      - name: Download Windows release assets
        uses: actions/download-artifact@d3f86a106a0bac45b974a628896c90dbdf5c8093 # v4
        with:
          name: windows-release-assets
          path: verified/windows
"""
windows_export_evidence_download = """      - name: Download Windows native evidence
        uses: actions/download-artifact@d3f86a106a0bac45b974a628896c90dbdf5c8093 # v4
        with:
          name: windows-native-evidence
          path: verified/windows-native-evidence
"""
windows_export_upload = """      - name: Retain Windows export verifier report
        uses: actions/upload-artifact@ea165f8d65b6e75b540449e92b4886f43607fa02 # v4
        with:
          name: windows-export-rehearsal-verifier
          path: audit/windows-export-rehearsal.txt
          if-no-files-found: error
"""
windows_export_required_checks = (
    '          expected = ("Iris-windows.zip", "Iris-windows-setup.exe",\n',
    '                      "release-package-result.json", "product-inventory.json")\n',
    '          if result.get("status") != "pass":\n',
    '          for field, name in (("zip_sha256", "Iris-windows.zip"),\n',
    '                              ("installer_sha256", "Iris-windows-setup.exe")):\n',
    '              actual = sha256(assets / name)\n',
    '              if recorded != actual:\n',
    '          if not isinstance(files, list) or not 1 <= len(files) <= 256:\n',
    '          native = evidence / "windows-native-evidence.json"\n',
    '          if not native.is_file() or native.stat().st_size <= 0:\n',
    '          if len(text.encode("utf-8")) > 4096:\n',
    '          report = Path("audit/windows-export-rehearsal.txt")\n',
)

windows_export_publish_tokens = re.compile(
    r"softprops/action-gh-release|gh\s+release|git\s+tag|"
    r"git\s+push[^\n]*(?:refs/tags|--tags|\btag\b)|actions/create-release", re.IGNORECASE,
)


def windows_release_export_rehearsal_contract(workflow=ci):
    """Dispatch-only export rehearsal verifies the exact-SHA handoff without publishing."""
    caller = ci_job_block("windows-release-export-rehearsal", workflow)
    gate = ci_job_block("windows-release-export-gate", workflow)
    if caller.rstrip("\n") != windows_export_caller.rstrip("\n"):
        return False
    if "validate_pdfium_candidate" in caller:
        return False
    if not gate:
        return False
    if re.findall(r"(?m)^    if: (.*)$", gate) != ["github.event_name == 'workflow_dispatch' && inputs.windows_release_rehearsal"]:
        return False
    if (
        "    needs: windows-release-export-rehearsal\n" not in gate
        or "    runs-on: ubuntu-latest\n" not in gate
        or "    permissions:\n      contents: read\n" not in gate
        or windows_export_checkout not in gate
        or windows_export_assets_download not in gate
        or windows_export_evidence_download not in gate
        or windows_export_upload not in gate
    ):
        return False
    verify = ci_step_block(
        "Verify exact-SHA Windows release export", "windows-release-export-gate", workflow
    )
    return (
        all(snippet in verify for snippet in windows_export_required_checks)
        and not windows_export_publish_tokens.search(caller + gate)
    )


def windows_installed_preview_contract():
    """Release runs the validated installed-tree preview smoke before uninstall."""
    package = ci_job_block("package-windows", release)
    smoke = ci_step_block("Smoke-test Windows installer", "package-windows", release)
    download = ci_step_block("Download validated preview smoke assets", "package-windows", release)
    retain = ci_step_block("Retain windows audit evidence", "package-windows", release)
    gate = ci_step_block("Verify final Windows installed preview evidence", "verify-release", release)
    if not (package and smoke and download and retain and gate):
        return False
    try:
        install = smoke.index("Start-Process -FilePath $setup -Wait")
        startup = smoke.index("windows-installed-smoke.py startup")
        preview = smoke.index("windows-installed-smoke.py installed-preview")
        uninstall = smoke.index("Start-Process -FilePath $uninstaller.FullName -Wait")
    except ValueError:
        return False
    if not install < startup < preview < uninstall:
        return False
    if "cargo build" in package:
        return False
    if not all(needle in download for needle in (
        "name: windows-preview-smoke-assets\n",
        "path: verified/windows-preview\n",
    )):
        return False
    if not all(needle in smoke for needle in (
        '--helper "verified/windows-preview/preview_corpus_smoke.exe"',
        '--corpus "verified/windows-preview/corpus"',
        "--output audit/windows-installer-preview.json",
        'throw "Windows installed preview smoke failed"',
    )):
        return False
    if "audit/windows-installer-preview.json" not in retain:
        return False
    if not all(needle in gate for needle in (
        "windows-installed-smoke.py installed-preview-check",
        "--setup dist/release/Iris-windows-setup.exe",
        "--evidence audit/windows/windows-installer-preview.json",
    )):
        return False
    return all(needle in installed_smoke for needle in (
        'PREVIEW_PHASES = ("payload_verification", "preview_smoke", "runtime_binding")',
        "[str(install_dir), str(tool_dir)]",
        '"GITHUB_TOKEN", RUNTIME_ENV.upper()',
        "must live outside the installed tree",
        "require_runtime(runtimes[0]",
        'record["installer_sha256"] = payload["installer_sha256"]',
        'record["inventory_sha256"] = payload["inventory_sha256"]',
    ))


def windows_release_export_mutation_regression():
    """Prove the export rehearsal guard rejects each unsafe mutation."""
    caller = ci_job_block("windows-release-export-rehearsal")
    gate = ci_job_block("windows-release-export-gate")
    verify = ci_step_block("Verify exact-SHA Windows release export", "windows-release-export-gate")
    if not (caller and gate and verify):
        return False

    wrong_trigger = caller.replace(
        "    if: github.event_name == 'workflow_dispatch' && inputs.windows_release_rehearsal\n",
        "    if: github.event_name == 'push'\n", 1,
    )
    export_false = caller.replace(
        "      export_release_assets: true\n",
        "      export_release_assets: false\n", 1,
    )
    hash_check = (
        '              actual = sha256(assets / name)\n'
        '              if recorded != actual:\n'
        '                  raise SystemExit(f"{field} mismatch: {recorded} != {actual}")\n'
    )
    native_check = (
        '          native = evidence / "windows-native-evidence.json"\n'
        '          if not native.is_file() or native.stat().st_size <= 0:\n'
        '              raise SystemExit("native evidence JSON is missing or empty")\n'
        '          json.loads(native.read_text(encoding="utf-8"))\n'
    )
    publish_step = gate.rstrip("\n") + (
        "\n      - name: Publish release\n"
        "        run: gh release create v0.0.0 verified/windows/Iris-windows.zip\n"
    )
    mutants = {
        "wrong trigger": ci.replace(caller, wrong_trigger, 1),
        "export false": ci.replace(caller, export_false, 1),
        "removed hash check": ci.replace(verify, verify.replace(hash_check, "", 1), 1),
        "removed native-evidence check": ci.replace(verify, verify.replace(native_check, "", 1), 1),
        "added publish step": ci.replace(gate, publish_step, 1),
    }
    return (
        windows_release_export_rehearsal_contract()
        and all(
            mutated != ci and not windows_release_export_rehearsal_contract(workflow=mutated)
            for mutated in mutants.values()
        )
    )


def ffmpeg_source_probe_contract():
    # The live probe and the test matrix must not depend on each other. Match
    # the entire probe job to keep the marker check after checkout and log-only.
    return (
        ci_matrix_job_has("test", "os: [ubuntu-latest, macos-latest]")
        and "\n    needs:" not in ci_job_block("test")
        and ci_step_block("FFmpeg source probe offline regression", "test").startswith(
            "      - name: FFmpeg source probe offline regression\n"
            "        if: matrix.os == 'ubuntu-latest'\n"
            "        run: python3 scripts/test-ffmpeg-source-probe.py\n"
        )
        and ci.count("scripts/ffmpeg-source-probe.py") == 1
        and re.fullmatch(
            r"""  ffmpeg-source-probe:
    if: >-
      github\.event_name == 'workflow_dispatch' &&
      github\.ref == 'refs/heads/mizu' &&
      inputs\.native_validation
    runs-on: ubuntu-latest
    timeout-minutes: 5
    permissions:
      contents: read
    steps:
      - uses: actions/checkout@[0-9a-f]{40}(?: #[^\n]+)?
        with:
          ref: \$\{\{ github\.sha \}\}
          persist-credentials: false

(?:      #[^\n]+\n)*      - name: Verify opted-in FFmpeg source candidate
        if: hashFiles\('ffmpeg-source-probe\.request'\) != ''
        run: python3 scripts/ffmpeg-source-probe\.py --request ffmpeg-source-probe\.request
\n*""",
            ci_job_block("ffmpeg-source-probe"),
        )
        # The manual fallback remains dispatch-only, read-only, exact-SHA and log-only.
        and re.fullmatch(
            r"""name: [^\n]+

(?:#[^\n]+\n)*on:
  workflow_dispatch:

permissions:
  contents: read

jobs:
  probe:
    runs-on: ubuntu-24\.04
    timeout-minutes: 5
    steps:
      - uses: actions/checkout@[0-9a-f]{40}(?: #[^\n]+)?
        with:
          ref: \$\{\{ github\.sha \}\}
          persist-credentials: false
      - name: Verify upstream candidate
        run: python3 scripts/ffmpeg-source-probe\.py
""",
            source_probe,
        )
    )


def pdfium_8193_probe_contract():
    # Match the whole job: only manual mizu dispatch, read-only, independent of
    # the test matrix and no artifact upload. The script validates marker bytes.
    return (
        ci.count("scripts/pdfium-8193-provenance-probe.py") == 1
        and ci_step_block("PDFium 8193 provenance probe offline regression", "test").strip() ==
        """- name: PDFium 8193 provenance probe offline regression
        if: matrix.os == 'ubuntu-latest'
        run: python3 scripts/test-pdfium-8193-provenance-probe.py"""
        and re.fullmatch(
            r"""  pdfium-8193-provenance-probe:
    if: >-
      github\.event_name == 'workflow_dispatch' &&
      github\.ref == 'refs/heads/mizu' &&
      inputs\.native_validation
    runs-on: ubuntu-latest
    timeout-minutes: 5
    permissions:
      contents: read
      attestations: read
    steps:
      - uses: actions/checkout@[0-9a-f]{40}(?: #[^\n]+)?
        with:
          ref: \$\{\{ github\.sha \}\}
          persist-credentials: false

(?:      #[^\n]+\n)*      - name: Verify opted-in PDFium 8193 release asset provenance
        if: hashFiles\('pdfium-8193-provenance-probe\.request'\) != ''
        env:
          GH_TOKEN: \$\{\{ github\.token \}\}
        run: python3 scripts/pdfium-8193-provenance-probe\.py
\n*""",
            ci_job_block("pdfium-8193-provenance-probe"),
        )
    )


def pdfium_8193_compatibility_contract():
    job = ci_job_block("pdfium-8193-compatibility")
    return (
        job.startswith("  pdfium-8193-compatibility:\n"
                       "    if: github.event_name == 'workflow_dispatch' && github.ref == 'refs/heads/mizu' && inputs.native_validation\n")
        and job.count("if: hashFiles('pdfium-8193-compatibility.request') != ''") == 4
        and "os: [ubuntu-latest, windows-2022]" in job
        and "runs-on: ${{ matrix.os }}" in job
        and "ref: ${{ github.sha }}" in job
        and "persist-credentials: false" in job
        and "attestations: read" in job
        and "actions/setup-python@ece7cb06caefa5fff74198d8649806c4678c61a1 # v6" in job
        and "python-version: '3.13'" in job
        and "--no-default-features --features pdf --example pdf_thumbnail_smoke --locked" in job
        and "name: Compare opted-in PDFium 8193 with shipped 8138" in job
        and "python3 scripts/pdfium-8193-compatibility.py --request pdfium-8193-compatibility.request --smoke-dir target/release/examples" in job
        and "validate_pdfium_8193" not in ci
        and ci.count("scripts/pdfium-8193-compatibility.py") == 1
        and "validate_pdfium_8193" not in release + win_validation
        and not any(token in job for token in ("upload-artifact", "IRIS_PDFIUM_PROFILE", "publish", "sudo"))
    )


release_preflight = ci_job_block("release-preflight", release)
release_verify = ci_job_block("verify-release", release)
tag_version_guard = ci_step_block("Check tag matches crate version", "release-preflight", release)

checks = {
    "Final macOS installer trust runs before publication and is offline-tested": (
        release.count(installer_verify) == 1 and release.count(installer_check) == 1
        and "        run: python3 scripts/test-macos-installer-trust.py\n" in release
        and release_macos_job.index("      - name: Verify macOS artifact\n")
        < release_macos_job.index("      - name: Verify final macOS installer trust\n")
        < release_macos_job.index("      - name: Stage macOS release assets\n")
        and release_verify.index("      - name: Download staged release assets\n")
        < release_verify.index("      - name: Verify release policy (not legal approval)\n")
        < release_verify.index("      - name: Verify complete release set\n")
        < release_verify.index("      - name: Verify final macOS installer trust evidence\n")
    ),
    "A clean macOS runner rehearses the exact uploaded installer": (
        "        run: python3 scripts/test-macos-installer-smoke.py\n" in release
        and "    needs: [release-preflight, package-macos]\n" in release_macos_smoke
        and "    runs-on: macos-latest\n    timeout-minutes: 10\n" in release_macos_smoke
        and "          ref: ${{ needs.release-preflight.outputs.source_sha }}\n"
            "          persist-credentials: false\n" in release_macos_smoke
        and "          name: release-macos\n" in workflow_step(release_macos_job, "Stage macOS release assets")
        and "            dist/macos/Iris-macos.pkg\n            dist/macos/Iris-macos.pkg.sha256\n"
        in workflow_step(release_macos_job, "Stage macOS release assets")
        and "          name: release-macos\n          path: dist/macos\n"
        in workflow_step(release_macos_smoke, "Download final macOS release assets")
        and "          python3 scripts/macos-installer-smoke.py --pkg dist/macos/Iris-macos.pkg\n"
            "          --output audit/macos-installer-smoke.json\n"
        in workflow_step(release_macos_smoke, "Install and launch final macOS package")
        and "        if: ${{ !cancelled() }}\n" in workflow_step(
            release_macos_smoke, "Retain macOS installer rehearsal evidence")
        and "          path: audit/macos-installer-smoke.json\n" in workflow_step(
            release_macos_smoke, "Retain macOS installer rehearsal evidence")
        and "        if: ${{ !cancelled() && steps.final_macos_assets.outcome == 'success' }}\n"
        in workflow_step(release_macos_smoke, "Install and launch final macOS package")
        and not any(text in release_macos_smoke for text in (
            "secrets.", "macos-signing-provision.py", "continue-on-error", "package-macos-app.sh", "xattr", "spctl --"))
    ),
    "Preview corpus CI retries and delay cap keep operator overrides": all(
        f"IRIS_PREVIEW_CORPUS_RETRIES: ${{{{ vars.IRIS_PREVIEW_CORPUS_RETRIES || {retries} }}}}" in workflow
        and f"IRIS_PREVIEW_CORPUS_MAX_RETRY_DELAY_SECONDS: ${{{{ vars.IRIS_PREVIEW_CORPUS_MAX_RETRY_DELAY_SECONDS || {cap} }}}}" in workflow
        for workflow, retries, cap in (
            (ci, "4", "30"), (linux, "4", "30"), (macos, "4", "30"),
            (media_probe, "'4'", "'30'"),
        )
    ),
    "All release audit jobs inherit the operator-configured native component bound": (
        "\n  IRIS_RELEASE_AUDIT_MAX_NATIVE_COMPONENTS: "
        "${{ vars.IRIS_RELEASE_AUDIT_MAX_NATIVE_COMPONENTS || 4096 }}\n" in release
        and release.count("IRIS_RELEASE_AUDIT_MAX_NATIVE_COMPONENTS:") == 1
        and "--max-native-components" not in release
    ),
    "Every production release audit consumes a generated, required platform closure": all(
        f"          python3 scripts/posix-native-evidence.py generate \\\n"
        f"            --platform {platform} \\\n"
        f"            --stage dist/{platform} \\\n"
        f"            --mapping packaging/native-evidence/{platform}-mapping.json \\\n"
        f"            --output audit/native-evidence/{platform}.json \\\n"
        f"            --report audit/native-evidence/{platform}-review.json\n" in release
        and f"        run: python scripts/release-audit.py {platform} --output audit/{platform}.json "
        f"--native-evidence audit/native-evidence/{platform}.json "
        "--require-native-evidence\n" in release
        and f"            audit/native-evidence/{platform}.json\n" in release
        for platform in ("macos", "linux")
    ) and ("        run: python scripts/release-audit.py windows --output audit/windows.json "
           "--native-evidence verified/windows-native-evidence/windows-native-closure.json "
           "--require-native-evidence\n" in release)
    and "      - name: Validate POSIX native-evidence producer offline\n" in release
    and "        run: python scripts/test-posix-native-evidence.py\n" in release
    and "packaging/native-evidence/windows.json" not in release
    and len(re.findall(r"run: python scripts/release-audit\.py ", release)) == 3,
    "Windows release consumes reviewed native-stage evidence end to end": (
        "        if: ${{ inputs.export_release_assets }}\n"
        "        uses: actions/upload-artifact@ea165f8d65b6e75b540449e92b4886f43607fa02 # v4\n"
        "        with:\n"
        "          name: windows-native-evidence\n" in win_validation
        and "python3 scripts/windows-native-evidence.py prepare" in win_validation
        and "          name: windows-native-evidence\n"
        "          path: verified/windows-native-evidence\n" in release
        and "python3 scripts/windows-native-evidence.py seal" in release
        and "--require-native-evidence" in release
    ),
    "CI reruns bounded SMB diagnostics for exact invalid-parameter/access-denied statuses": (
        smb_diagnostic_status_contract()
        and "IRIS_PERF_SKIP_SFTP=1" in ci
        and "IRIS_PERF_SMB_LOG_LEVEL=10" in ci
        and "          exit \"$status\"\n" in ci
    ),
    "CI mizu exclusion and all-tag filter": """  push:
    branches-ignore:
      - mizu
    tags:
      - '**'
""" in ci,
    "CI invokes the reusable prototype only on manual dispatch": """  windows-ffmpeg-prototype:
    if: github.event_name == 'workflow_dispatch' && inputs.native_validation
    permissions:
      contents: read
    uses: ./.github/workflows/windows-ffmpeg-prototype.yml
""" in ci,
    "prototype keeps workflow_call and has no duplicate standalone push": (
        "  workflow_call:\n" in prototype_triggers
        and re.findall(r"^  ([a-z_]+):", prototype_triggers, re.MULTILINE)
        == ["workflow_call", "pull_request"]
    ),
    "prototype PRs target only dev with relevant build paths": prototype_event_contract("pull_request"),
    "prototype tests the pinned vcpkg fallback before native bootstrap": (
        prototype.count("./scripts/test-bootstrap-pinned-vcpkg.ps1") == 1
        and prototype.index("./scripts/test-bootstrap-pinned-vcpkg.ps1")
        < prototype.index("# Pinned vcpkg source checkout")
    ),
    "prototype passes configurable vcpkg retry defaults to the helper": all(
        f"    {setting}: ${{{{ vars.{setting} || {default} }}}}" in prototype
        and f'if ([string]::IsNullOrWhiteSpace($env:{setting})) {{ "{default}" }} else {{ $env:{setting} }}' in prototype
        for setting, default in (
            ("IRIS_PROTOTYPE_VCPKG_BOOTSTRAP_RETRIES", 1),
            ("IRIS_PROTOTYPE_VCPKG_BOOTSTRAP_RETRY_DELAY_SECONDS", 2),
        )
    ),
    "CI invokes the Linux runtime audit only on manual dispatch": """  linux-ffmpeg-validation:
    if: github.event_name == 'workflow_dispatch' && inputs.native_validation
    permissions:
      contents: read
    uses: ./.github/workflows/linux-ffmpeg-validation.yml
""" in ci,
    "Linux runtime audit is reusable, not independently registered": """on:
  workflow_call:
""" in linux
    and all(trigger not in linux for trigger in ("  workflow_dispatch:", "  pull_request:", "  push:")),
    "FFmpeg source probe runs independently of the test matrix and retains its manual fallback": (
        ffmpeg_source_probe_contract()
    ),
    "PDFium 8193 downloads stay in the opted-in, dispatch-only mizu job": pdfium_8193_probe_contract(),
    "Media Foundation probe resolves runner temp from a step, not job-level context": (
        "runner.temp" not in media_probe
        and "    steps:\n" in media_probe
        and "Join-Path $env:RUNNER_TEMP" in media_probe
        and "\"IRIS_MF_TEMP_ROOT=$root\" >> $env:GITHUB_ENV" in media_probe
        and "if: always()" in media_probe
        and "actions/upload-artifact@" not in media_probe
    ),
    "CI invokes the macOS runtime audit only on manual dispatch": """  macos-runtime-validation:
    if: github.event_name == 'workflow_dispatch' && inputs.native_validation
    permissions:
      contents: read
    uses: ./.github/workflows/macos-runtime-validation.yml
""" in ci and ci.count(macos_call) == 1,
    "macOS workspace checks use the pinned production FFmpeg prefix": macos_workspace_ffmpeg_contract(),
    "macOS runtime audit is workflow_call only": """on:
  workflow_call:

permissions:
""" in macos,
    "macOS runtime audit preserves the default product feature variant": "      IRIS_BUILD_VARIANT: product\n" in macos,
    "macOS runtime audit checks out the caller's exact SHA without credentials": """      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7
        with:
          ref: ${{ github.sha }}
          persist-credentials: false
""" in macos,
    "macOS runtime audit uploads only its JSON reports": macos_uploads == ["""          name: macos-runtime-audit
          if-no-files-found: error
          path: |
            audit/macos.json
            audit/macos-product.json
            audit/release-policy-macos.json
            audit/macos-candidate.json
            audit/native-evidence/macos-product.json
            audit/native-evidence/macos-product-review.json
            audit/macos-app-zip-startup.json
            audit/macos-installer-smoke.json
"""] and macos.count("actions/upload-artifact@") == 1 and "audit/macos-candidate.json" in macos,
    "macOS Homebrew baseline is explicitly report-only": (
        all(fragment in macos_baseline_step for fragment in (
            "continue-on-error: true",
            "if brew install ffmpeg; then",
            "if IRIS_MACOS_REPORT_ONLY=1 IRIS_MACOS_FFMPEG_BASELINE=1 ./scripts/package-macos-app.sh; then",
            "if python3 scripts/release-audit.py macos --output audit/macos.json; then",
            "stage=provisioning",
            "stage=package",
            "stage=audit",
            "GITHUB_OUTPUT",
            "Report-only Homebrew baseline package and audit.",
            '"status":"unavailable"',
            "Homebrew FFmpeg provisioning failed",
            "Homebrew baseline app packaging failed",
            "Homebrew baseline audit failed",
            "::notice::Report-only Homebrew baseline failed at $stage",
            "exit 1",
        ))
        and macos.count("continue-on-error: true") == 1
        and not any(token in macos_baseline_step for token in ("$RUNNER_TEMP", "$GITHUB_WORKSPACE"))
    ),
    "macOS production audit is independent and requires successful prerequisites": """      - name: Audit pinned production package
        if: ${{ !cancelled() && steps.candidate_contracts.outcome == 'success' }}
        shell: bash
        run: |
          # Exercise the same default-product runtime/staging/sign/archive path
          # without credentials or publication. Retain only bounded JSON evidence.
          trap 'rm -rf dist/macos target/package-macos' EXIT
          ./scripts/package-macos-app.sh
          python3 scripts/macos-ffmpeg.py check dist/macos/Iris.app
          python3 scripts/posix-native-evidence.py generate --platform macos --stage dist/macos --mapping packaging/native-evidence/macos-mapping.json --output audit/native-evidence/macos-product.json --report audit/native-evidence/macos-product-review.json
          python3 scripts/release-audit.py macos --output audit/macos-product.json --native-evidence audit/native-evidence/macos-product.json --require-native-evidence
""" in macos,
    "macOS candidate runs after baseline failure only when its prerequisites passed": """      - name: Check candidate contracts
        id: candidate_contracts
""" in macos
    and """      - name: Validate pinned candidate
        # Collect the candidate JSON even if either audit failed, provided the
        # candidate contracts passed and the job was not cancelled.
        if: ${{ !cancelled() && steps.candidate_contracts.outcome == 'success' }}
""" in macos
    and """          trap 'rm -rf dist/macos target/macos-runtime-validation' EXIT
          python3 scripts/macos-ffmpeg.py validate audit/macos-candidate.json""" in macos,
    "macOS validation cleans temporary apps before retaining evidence": """      - name: Clean temporary bytes even after interruption
        if: always()
        run: rm -rf dist/macos target/package-macos target/macos-runtime-validation
      - name: Retain JSON evidence only
        if: always()
        uses: actions/upload-artifact@ea165f8d65b6e75b540449e92b4886f43607fa02 # v4
""" in macos,
    "preview corpus network smoke follows local and native integration tests": all(
        ci.index(f"      - name: {step}")
        < ci.index("      - name: Default-feature preview corpus correctness and bounded latency smoke")
        for step in (
            "Samba failure log selection regression",
            "Darwin native Samba startup regression",
            "Samba test-server policy regression",
            "Native SFTP and SMB container integration",
            "Native SMB 3.0 AES-CCM compatibility",
            "Native SMB 2.1 signed compatibility",
            "Fuzz smoke",
        )
    ),
    "Release workflow pins external actions to commit SHAs": release_actions_are_pinned(),
    "Dispatch and v-tag pushes share read-only release verification before tag-only publication":
        release_verification_contract(),
    "Release tags are checked against main and the workspace version before package jobs": (
        "          fetch-depth: 0\n" in release_preflight
        and main_tag_guard in release_preflight
        and re.findall(r"(?m)^        if: (.*)$", tag_version_guard) == ["github.event_name == 'push'"]
        and 'version="${GITHUB_REF_NAME#v}"' in tag_version_guard
        and 'if [[ "$workspace_version" != "$version" ]]; then' in tag_version_guard
        and "version: ${{ steps.source.outputs.version }}" in release_preflight
        and 'echo "version=$version" >> "$GITHUB_OUTPUT"' in ci_step_block(
            "Resolve package source and workspace version", "release-preflight", release)
        and all(
            f"  {job}:\n    needs: release-preflight\n" in release
            for job in ("package-macos", "package-linux")
        )
        and "  windows-product-assets:\n    needs: release-preflight\n" in release
        and "  package-windows:\n    needs: [release-preflight, windows-product-assets]\n" in release
    ),
    "Trash path preflight regressions run on Ubuntu and Windows outside container smoke": ci_matrix_job_has(
        "trash-path-preflight",
        "os: [ubuntu-latest, windows-latest]",
        "cargo test -p iris-platform-integration --lib trash::exact_items::tests:: --locked",
    ),
    "Trash redo receipt regression runs on Ubuntu and Windows outside container smoke": ci_matrix_job_has(
        "trash-redo-receipts",
        "os: [ubuntu-latest, windows-latest]",
        "cargo test -p iris-ui-shell --lib update::undo_ops::tests::trash_redo_passes_fresh_receipts_to_next_undo --locked --no-default-features --features minimal",
    ),
    "Private copy destination regression runs on Unix CI outside native smoke": ci_matrix_job_has(
        "copy-private-destinations",
        "os: [ubuntu-latest, macos-latest]",
        "cargo test -p iris-platform-integration --lib copy::tests::new_copy_destinations_are_private_until_success_under_umask --locked",
    ),
    "Matrix runner contracts reject a forced single Ubuntu runner": matrix_runner_mutation_regression(),
    "CI test job checkout does not persist Git credentials": (
        "\n      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7\n"
        "        with:\n          persist-credentials: false\n"
    ) in ci_job_block("test"),
    "Workspace tests run unconditionally in the main CI test job": workspace_tests_unconditional(),
    "Workspace-tests guard rejects a disabled Tests step": workspace_tests_mutation_regression(),
    "Workspace-tests guard rejects a gated test job": workspace_tests_job_gate_mutation_regression(),
    "Source-safety scan runs second after checkout and keeps its 131-token limit":
        source_safety_scan_contract(),
    "Source-safety scan contract rejects unnamed preceding steps and late relocation":
        source_safety_scan_mutation_regression(),
    "Workflow contract checks run independently of platform integration": ci_job_has(
        "workflow-contracts",
        "run: python3 scripts/test-workflow-triggers.py",
    ),
    "Windows vcpkg jobs restore runner Ninja after MSVC setup": windows_vcpkg_ninja_contract(),
    "Windows vcpkg jobs use the shared bootstrap after checkout and before native builds":
        windows_vcpkg_bootstrap_workflow_contract(),
    "Windows vcpkg reuse and fallback require the pinned executable digest before execution":
        windows_vcpkg_runner_reuse_contract(),
    "Windows vcpkg version gate rejects arbitrary revision suffixes":
        windows_vcpkg_version_contract(),
    "Windows vcpkg retries are opt-in and limited to download timeouts":
        windows_vcpkg_timeout_contract(),
    "Windows path regressions execute exact Windows-only lib tests": windows_path_regression_contract(),
    "Windows LocalFS handle and stable-ID probes use separate targeted test filters": windows_localfs_move_probes_contract(),
    "Windows SFTP named-pipe tests execute in windows-minimal": windows_sftp_agent_contract(),
    "Pinned actionlint findings are baseline-compared without ignored rules": pinned_actionlint_contract(),
    "Product-CI macOS evidence comes from the exact production stage before its audit": (
        in_order(macos_product_step, "./scripts/package-macos-app.sh",
                 "python3 scripts/macos-ffmpeg.py check dist/macos/Iris.app",
                 macos_generate, macos_product_audit)
        and macos.count(macos_generate) == 1
        and macos.count(macos_product_audit) == 1
    ),
    "Product-CI Homebrew baseline stays report-only": (
        macos_baseline_audit in audit_commands(macos)
        and "posix-native-evidence" not in macos_baseline_step
        and "--require-native-evidence" not in macos_baseline_step
    ),
    "Product-CI Linux evidence and audit run before smoke copies": (
        linux_pristine_stage_order()
        and has_run_line(workflow_step(linux, evidence_step), linux_generate)
        and has_run_line(workflow_step(linux, audit_step), linux_audit)
        and linux.count(linux_generate) == 1
        and linux.count(linux_audit) == 1
    ),
    "Product-CI retains both native-evidence sidecars and review reports": (
        linux_upload in linux and linux.count("uses: actions/upload-artifact@") == 1
    ),
    "Product-CI macOS audit runs the release-policy driver on the exact staged report": (
        has_run_line(macos_policy_step, macos_policy_report)
        and macos.count(macos_policy_report) == 1
        and "--expect-blocker" not in macos_policy_step
        and "continue-on-error" not in macos_policy_step
        and "audit/release-policy-macos.json" in macos
        and macos.index(macos_product_audit) < macos.index(macos_policy_report)
        < macos.index("      - name: Validate pinned candidate\n")
    ),
    "Product-CI Linux audit records the expected PDFium denial instead of passing": (
        has_run_line(linux_policy_step, linux_policy_report)
        and linux.count(linux_policy_report) == 1
        and "continue-on-error" not in linux_policy_step
        and "|| true" not in linux_policy_step
        and linux.index(linux_audit) < linux.index(linux_policy_report)
        < linux.index("      - name: Locked offline Rust checks and smoke build\n")
        and "audit/release-policy-linux.json" in linux
    ),
    "Single-report driver reuses the tag-gate policy check without new packages": (
        "release_policy.validate(" in driver_source
        and "release_policy.load_policy(" in driver_source
        and "release_policy.workspace_packages()" in driver_source
        and "IRIS_RELEASE_AUDIT_MAX_REPORT_BYTES" in driver_source
        and "IRIS_RELEASE_POLICY_MAX_BYTES" in driver_source
        and not any(token in driver_source for token in (
            "forbidden_ffmpeg_flags", "ffmpeg_components", "allowed_licenses",
            "attestation_verified", "native-closure",
        ))
    ),
    "CI runs the release-policy report driver behavioral tests": (
        ci.count("run: python3 scripts/test-release-policy-report.py") == 1
        and "test-release-policy-report.py" not in macos + linux
    ),
    "Product-CI audit lines have no bypass or bound overrides": (
        audit_commands(macos) == [macos_baseline_audit, macos_product_audit]
        and audit_commands(linux) == [linux_audit]
        and not any(flag in macos + linux for flag in (
            "--ignore", "--allow-unmapped", "--skip-native", "--max-report-bytes",
            "--max-native-files", "--max-cargo-packages", "--max-native-components",
        ))
    ),
    "Product-CI adds no package build, Release dispatch or tag": (
        macos.count("./scripts/package-macos-app.sh") == 2
        and linux.count("./scripts/package-linux-appdir.sh") == 1
        and all(token not in workflow for workflow in (macos, linux) for token in (
            "release.yml", "workflow_dispatch:", "softprops/action-gh-release",
            "gh release", "git tag", "refs/tags/", "actions/create-release",
        ))
    ),
    "Release and product-CI keep release audit bounds": all(
        f"\n{indent}{line}\n" in workflow
        for workflow, indent in ((release, "  "), (macos, "      "), (linux, "      "))
        for line in audit_bounds
    ),
    "Product-CI keeps PDFium scope and release hold": (
        'IRIS_VERIFY_PDFIUM_PROVENANCE: "0"' in linux
        and "pdfium['attestation']['status'] == 'not_attempted'" in linux
        and "Untested by this product-CI gate: verified PDFium attestation, Windows closure, tag-only publish." in linux
    ),
    "SMB adapter fake-server regressions run separately from native container smoke": ci_job_has(
        "smb-adapter-unit",
        "cargo test -p iris-backends --lib smb::adapter::tests:: --locked",
    ),
    "SMB client unit suite isolates SMB signing and encryption KDF vectors from container smoke": ci_job_has(
        "smb3-signing-kdf",
        "cargo test -p iris-smb-client --lib --locked",
    ),
    "Scheduled long fuzz builds for the ASan-compatible GNU target":
        fuzz_long_uses_asan_compatible_target(),
    "CI manual, pull-request, and scheduled triggers": all(
        trigger in ci for trigger in ("  workflow_dispatch:\n", "  pull_request:\n", "  schedule:\n")
    ),
    "PDFium 8193 runtime compatibility requires explicit dispatch and retains no artifacts":
        pdfium_8193_compatibility_contract(),
    "CI dispatch inputs opt in to unshipped PDFium candidates": ci_triggers == """  push:
    branches-ignore:
      - mizu
    tags:
      - '**'
  pull_request:
  workflow_dispatch:
    inputs:
      validate_pdfium_candidate:
        description: Validate the unshipped PDFium 8179 candidate under the production gate
        type: boolean
        default: false
      parity_aa_macos:
        description: Run report-only macOS A/A, positive-control and 32-round schedule diagnostics
        type: boolean
        default: false
      parity_aa_windows:
        description: Run report-only Windows A/A, positive-control and 32-round schedule diagnostics
        type: boolean
        default: false
      parity_aa_repeated_linux:
        description: Run report-only repeated Linux A/A diagnostics
        type: boolean
        default: false
      native_validation:
        description: Run native FFmpeg/PDFium validation and experiment jobs
        type: boolean
        default: false
      windows_release_rehearsal:
        description: Run Windows release-export rehearsal and gate
        type: boolean
        default: false
  schedule:
    - cron: "17 3 * * 1"
""",
    "Unshipped PDFium candidate step runs only on explicit dispatch opt-in": (
        pdfium_candidate_gate in pdfium_candidate_step
        and 'IRIS_PDFIUM_PROFILE: "8179"' in pdfium_candidate_step
        and all(
            "        if: matrix.os == 'ubuntu-latest'\n" in ci_step_block(step, "test")
            for step in (
                "Package Linux AppDir and Debian installer",
                "Build PDFium smoke test",
                "Clean-installed and ranged PDFium regression tests",
            )
        )
    ),
    "PDFium attestation credential is unset before the native smoke": (
        in_order(
            pdfium_candidate_step,
            './scripts/fetch-pdfium-runtime.sh "$stage"',
            '[[ $status == verified ]] || { echo "PDFium candidate attestation status is $status" >&2; exit 1; }',
            "unset GH_TOKEN GITHUB_TOKEN",
            'export IRIS_PDFIUM_REQUIRE_LIBRARY="$library"',
            '(cd "$stage/usr/lib/iris" && "$GITHUB_WORKSPACE/target/release/examples/pdf_thumbnail_smoke") > "$output"',
        )
        and all(snippet in pdfium_candidate_step for snippet in (
            "if len(records) != 1:",
            'if record.get("required") is not True:',
            "if recorded != required:",
        ))
    ),
    "CI invokes Windows native validation only on manual dispatch": """  windows-ffmpeg-validation:
    if: github.event_name == 'workflow_dispatch' && inputs.native_validation
    permissions:
      contents: read
      attestations: read
    uses: ./.github/workflows/windows-ffmpeg-validation.yml
""" in ci,
    "Windows native validation is workflow_call only with a gated asset export": """on:
  workflow_call:
    inputs:
      export_release_assets:
"""
    in win_validation
    and all(
        trigger not in win_validation
        for trigger in ("  workflow_dispatch:", "  pull_request:", "  push:")
    ),
    "Windows native validation checks out the caller's exact SHA": """      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7
        with:
          ref: ${{ github.sha }}
          persist-credentials: false
""" in win_validation,
    "Dispatch-only parity rehearsal runs the release gate without publishing": parity_rehearsal_contract(),
    "Opt-level-3 parity diagnostic is manual, Linux-only and outside the release gate": parity_opt3_diagnostic_contract(),
    "Dispatch-only Windows export rehearsal verifies the exact-SHA handoff without publishing":
        windows_release_export_rehearsal_contract(),
    "Windows export rehearsal guard rejects trigger, export, evidence and publish mutations":
        windows_release_export_mutation_regression(),
    "Windows installed preview smoke runs after inventory and startup but before uninstall": (
        windows_installed_preview_contract()
        and "windows-installed-smoke.py installed-preview"
        in ci_step_block("Smoke-test Windows installer", "package-windows", release)
    ),
    "Windows installed preview helper comes from validation artifacts without a new cargo build": (
        "name: windows-preview-smoke-assets\n" in release
        and "cargo build" not in ci_job_block("package-windows", release)
    ),
    "Windows installed preview confines native search to the installed tree and system dirs": (
        "[str(install_dir), str(tool_dir)]" in installed_smoke
        and "must live outside the installed tree" in installed_smoke
        and "require_runtime(runtimes[0]" in installed_smoke
    ),
    "Windows installed preview report binds the exact Setup.exe and verified inventory": (
        "audit/windows-installer-preview.json" in release
        and 'record["installer_sha256"] = payload["installer_sha256"]' in installed_smoke
        and "installed-preview-check" in ci_job_block("verify-release", release)
    ),
    "Windows installer prerequisite failure still aborts the release smoke without bundling a redistributable": (
        'if ($install.ExitCode -ne 0) { throw "Installer failed: $($install.ExitCode)" }' in release
        and "python scripts/windows-installed-smoke.py startup" in release
        and all(token not in release.lower() and token not in win_validation.lower()
                for token in ("vc_redist", "vcredist.exe", "vcredist_x64.exe",
                              "winget install", "choco install vcredist"))
    ),
}
failed = [name for name, passed in checks.items() if not passed]
if failed:
    raise SystemExit("workflow trigger regression: " + "; ".join(failed))
print("CI trigger and reusable report-only audit dispatch checks passed")
