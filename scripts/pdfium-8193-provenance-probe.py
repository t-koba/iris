#!/usr/bin/env python3
"""Verify the PDFium 8193 publisher release assets without extracting them."""

import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory

sys.dont_write_bytecode = True
from pdfium_8193_publisher import ASSETS, PREDICATE_LIMIT, attest, download

MARKER = Path("pdfium-8193-provenance-probe.request")


def requested():
    # This marker is in the exact-SHA checkout, not in the download directory.
    if MARKER.is_symlink() or not MARKER.is_file():
        return False
    with MARKER.open("rb") as marker:
        return marker.read(5) == b"8193"


def main():
    assets = [dict(filename=name, bytes=None, sha256=None, attestation_verified=False) for name in ASSETS]
    report = dict(status="failed", assets=assets,
                  scope=f"Publisher provenance only; {PREDICATE_LIMIT}")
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
