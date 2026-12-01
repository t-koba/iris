#!/usr/bin/env python3
"""Report upstream FFmpeg candidate authenticity without extracting or keeping inputs."""

import argparse
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
from tempfile import TemporaryDirectory

VERSION = "8.1.4"


def requested(path):
    token = VERSION.encode("ascii")
    if path.is_symlink() or not path.is_file():
        return False
    with path.open("rb") as stream:
        return stream.read(len(token) + 1) == token


def fetch(url, path, max_bytes):
    # Ubuntu's curl enforces --max-filesize even without Content-Length.
    subprocess.run([
        "curl", "--disable", "--fail", "--silent", "--location", "--max-redirs", "3",
        "--proto", "=https", "--proto-redir", "=https",
        "--connect-timeout", "10", "--max-time", "60",
        "--max-filesize", str(max_bytes), "--output", path, "--", url,
    ], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    size = path.stat().st_size
    if not 0 < size <= max_bytes:
        raise ValueError("invalid download size")
    return size


def probe():
    verifier = runpy.run_path(str(Path(__file__).with_name("linux-ffmpeg.py")))
    policy = verifier["POLICY"]
    url = f"https://ffmpeg.org/releases/ffmpeg-{VERSION}.tar.xz"
    report = dict(version=VERSION, url=url, signature_url=url + ".asc",
                  key_url=policy["key_url"], fingerprint=policy["fingerprint"],
                  sha256=None, bytes=None, signature_verified=False, status="failed")
    stage = "temporary directory setup"
    try:
        with TemporaryDirectory(prefix="ffmpeg-source-probe-", dir=os.getenv("RUNNER_TEMP")) as tmp:
            work = Path(tmp)
            archive, signature, key = (work / name for name in (
                "source.tar.xz", "source.tar.xz.asc", "key.asc",
            ))
            stage = "archive download"
            size = fetch(url, archive, 32 * 1024 * 1024)
            report.update(sha256=verifier["digest"](archive), bytes=size)
            stage = "signature download"
            fetch(report["signature_url"], signature, 64 * 1024)
            stage = "key download"
            fetch(report["key_url"], key, 64 * 1024)

            gpg = ["gpg", "--no-options", "--batch", "--no-autostart",
                   "--no-auto-key-retrieve", "--homedir", work]
            stage = "key import"
            subprocess.run([*gpg, "--import", key], check=True, timeout=15,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            stage = "signature verification"
            status = subprocess.run(
                [*gpg, "--status-fd", "1", "--verify", signature, archive],
                check=True, timeout=15, text=True, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            ).stdout
            verifier["signature"](status)
            report["signature_verified"] = True
            stage = "temporary directory cleanup"
        report["status"] = "passed"
    except (OSError, subprocess.SubprocessError, ValueError):
        report["failure_stage"] = stage
        print(f"FFmpeg source probe failed during {stage}", file=sys.stderr)
        return 1
    finally:
        print(json.dumps(report, sort_keys=True))
    return 0


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--request", type=Path, help=f"require a marker containing exactly {VERSION}")
    args = parser.parse_args(argv)
    if args.request is not None and not requested(args.request):
        parser.error(f"request must be a regular file containing exactly {VERSION}")
    return probe()


if __name__ == "__main__":
    sys.exit(main())
