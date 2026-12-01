"""Shared immutable 8193 pins and publisher verification. Never extracts assets."""

import os
import subprocess

REPO = "bblanchon/pdfium-binaries"
RELEASE = "chromium/8193"
RELEASE_URL = f"https://github.com/{REPO}/releases/download/{RELEASE}/"
SIGNER_WORKFLOW = f"{REPO}/.github/workflows/build-all.yml"
SOURCE_REF = "refs/heads/master"
SOURCE_COMMIT = "02feff9f75486f5caac18147db45087b6ffbbec6"
PREDICATE = "https://slsa.dev/provenance/v1"
PREDICATE_LIMIT = "API predicate omits manual PDFium branch and V8 inputs."
MAX_BYTES = 4_100_000
ASSETS = {
    "pdfium-linux-x64.tgz": (3_959_400, "36c4e0662cd8189e43a67632dc39ed895ff80d68d51213058f17cc2d186845d3"),
    "pdfium-win-x64.tgz": (4_052_362, "7af887b8d1644395b5b2f536c67e58c8901e6cd5d3ae78b6d1aa94e6cb92017f"),
}


def run(command, timeout, **kwargs):
    subprocess.run(command, check=True, timeout=timeout, stdin=subprocess.DEVNULL,
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, **kwargs)


def download_command(name, output, limit):
    # The hosted Ubuntu curl (>= 8.4) also enforces the cap on streaming bodies
    # without Content-Length. Disable curlrc before processing any other option.
    return [
        "curl", "--disable", "--fail", "--silent", "--location", "--max-redirs", "3",
        "--proto", "=https", "--proto-redir", "=https",
        "--connect-timeout", "10", "--max-time", "45",
        "--max-filesize", str(limit), "--output", output, "--", RELEASE_URL + name,
    ]


def download(asset):
    run(download_command(asset.name, asset, MAX_BYTES), timeout=50)


def attest(asset, *, environ=None):
    # These filters identify the publisher's build workflow and checkout. The
    # API's SLSA predicate omits the manual PDFium branch and V8 inputs.
    run([
        "gh", "attestation", "verify", asset,
        "--repo", REPO, "--predicate-type", PREDICATE,
        "--signer-workflow", SIGNER_WORKFLOW,
        "--source-ref", SOURCE_REF,
        "--source-digest", SOURCE_COMMIT,
    ], timeout=60, cwd=asset.parent, env={
        **(os.environ if environ is None else environ), "GH_PROMPT_DISABLED": "1", "GH_CONFIG_DIR": str(asset.parent),
        "TMPDIR": str(asset.parent), "HOME": str(asset.parent), "XDG_CACHE_HOME": str(asset.parent),
    })
