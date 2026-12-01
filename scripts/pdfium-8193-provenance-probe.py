#!/usr/bin/env python3
"""Verify the PDFium 8193 publisher release assets without extracting them."""

import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory

MARKER = Path("pdfium-8193-provenance-probe.request")
REPO = "bblanchon/pdfium-binaries"
RELEASE_URL = f"https://github.com/{REPO}/releases/download/chromium/8193/"
MAX_BYTES = 4_100_000
ASSETS = {
    "pdfium-linux-x64.tgz": (3_959_400, "36c4e0662cd8189e43a67632dc39ed895ff80d68d51213058f17cc2d186845d3"),
    "pdfium-win-x64.tgz": (4_052_362, "7af887b8d1644395b5b2f536c67e58c8901e6cd5d3ae78b6d1aa94e6cb92017f"),
}


def requested():
    # This marker is in the exact-SHA checkout, not in the download directory.
    if MARKER.is_symlink() or not MARKER.is_file():
        return False
    with MARKER.open("rb") as marker:
        return marker.read(5) == b"8193"


def run(command, timeout, **kwargs):
    subprocess.run(command, check=True, timeout=timeout, stdin=subprocess.DEVNULL,
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, **kwargs)


def download(asset):
    # The hosted Ubuntu curl (>= 8.4) also enforces the cap on streaming bodies
    # without Content-Length. Disable curlrc before processing any other option.
    run([
        "curl", "--disable", "--fail", "--silent", "--location", "--max-redirs", "3",
        "--proto", "=https", "--proto-redir", "=https",
        "--connect-timeout", "10", "--max-time", "45",
        "--max-filesize", str(MAX_BYTES), "--output", asset, "--", RELEASE_URL + asset.name,
    ], timeout=50)


def attest(asset):
    # These filters identify the publisher's build workflow and checkout. The
    # API's SLSA predicate omits the manual PDFium branch and V8 inputs.
    run([
        "gh", "attestation", "verify", asset,
        "--repo", REPO, "--predicate-type", "https://slsa.dev/provenance/v1",
        "--signer-workflow", f"{REPO}/.github/workflows/build-all.yml",
        "--source-ref", "refs/heads/master",
        "--source-digest", "02feff9f75486f5caac18147db45087b6ffbbec6",
    ], timeout=60, cwd=asset.parent, env={
        **os.environ, "GH_PROMPT_DISABLED": "1", "GH_CONFIG_DIR": str(asset.parent),
        "TMPDIR": str(asset.parent), "HOME": str(asset.parent), "XDG_CACHE_HOME": str(asset.parent),
    })


def main():
    assets = [dict(filename=name, bytes=None, sha256=None, attestation_verified=False) for name in ASSETS]
    report = dict(status="failed", assets=assets,
                  scope="Publisher provenance only; API predicate omits manual PDFium branch and V8 inputs.")
    stage = "marker"
    filename = None
    try:
        if not requested():
            raise ValueError("invalid request marker")
        stage = "temp-setup"
        with TemporaryDirectory(prefix="pdfium-8193-probe-", dir=os.getenv("RUNNER_TEMP")) as tmp:
            for result in assets:
                filename = result["filename"]
                path = Path(tmp) / filename
                expected_size, expected_digest = ASSETS[filename]
                stage = "download"
                download(path)
                result["bytes"] = path.stat().st_size
                if result["bytes"] != expected_size:
                    raise ValueError("unexpected download size")
                stage = "hash"
                with path.open("rb") as archive:
                    result["sha256"] = hashlib.file_digest(archive, "sha256").hexdigest()
                if result["sha256"] != expected_digest:
                    raise ValueError("unexpected download digest")
                stage = "attestation"
                attest(path)
                result["attestation_verified"] = True
            stage, filename = "cleanup", None
        report["status"] = "passed"
    except (OSError, ValueError, subprocess.SubprocessError):
        report["failure_stage"] = stage
        if filename is not None:
            report["failed_asset"] = filename
    print(json.dumps(report, separators=(",", ":")))
    return int(report["status"] != "passed")


if __name__ == "__main__":
    sys.exit(main())
