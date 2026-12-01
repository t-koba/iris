#!/usr/bin/env python3
"""Run the dispatch-only PDFium 8193 preview compatibility gate."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
from threading import Timer

sys.dont_write_bytecode = True
from pdfium_8193_publisher import (
    ASSETS, PREDICATE, PREDICATE_LIMIT, RELEASE, REPO, SIGNER_WORKFLOW,
    SOURCE_COMMIT, SOURCE_REF, attest, download_command,
)
from pdfium_smoke import RUNTIME_ENV, require_runtime

PLATFORMS = {
    "linux": ("pdfium-linux-x64.tgz", "libpdfium.so", ("lib/libpdfium.so",), "pdf_thumbnail_smoke"),
    "win32": ("pdfium-win-x64.tgz", "pdfium.dll", ("bin/pdfium.dll", "pdfium.dll"), "pdf_thumbnail_smoke.exe"),
}
FIXTURES = {"nonuniform": (256, 256), "soft-mask": (256, 128)}
MAX_SMOKE_BYTES = 16_384
MAX_REPORT_BYTES = 4096
MAX_LIBRARY_BYTES = 64 * 1024 * 1024
SCOPE = f"PDF preview compatibility only; not a parity or release-readiness claim. {PREDICATE_LIMIT}"


def capped_output(command, limit, timeout, *, cwd, env):
    """Read at most limit+1 bytes, even if curl lacks streaming size enforcement."""
    with subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL, cwd=cwd, env=env) as child:
        deadline = Timer(timeout, child.kill)
        deadline.start()
        try:
            output = child.stdout.read(limit + 1)
            if len(output) > limit:
                raise ValueError("process output exceeds bound")
            if child.wait() != 0:
                raise ValueError("process failed or timed out")
            return output
        finally:
            deadline.cancel()
            if child.poll() is None:
                child.kill()
            deadline.join()


def download_pinned(archive, work, env):
    size, digest = ASSETS[archive.name]
    body = capped_output(download_command(archive.name, "-", size), size, 50, cwd=work, env=env)
    if len(body) != size or hashlib.sha256(body).hexdigest() != digest:
        raise ValueError("archive size or SHA-256 mismatch")
    archive.write_bytes(body)
    return {"name": archive.name, "bytes": size, "sha256": digest}


def stage_library(archive, library, names):
    """Copy only one regular runtime member to a caller-selected filename."""
    with tarfile.open(archive, "r:gz") as tar:
        members = [member for member in tar if member.name in names]
        if len(members) != 1:
            raise ValueError("expected one native library member")
        member = members[0]
        if not member.isreg() or member.issparse() or not 0 < member.size <= MAX_LIBRARY_BYTES:
            raise ValueError("invalid native library member")
        with tar.extractfile(member) as source, library.open("xb") as out:
            shutil.copyfileobj(source, out)
    with library.open("rb") as source:
        return {"name": library.name, "bytes": member.size,
                "sha256": hashlib.file_digest(source, "sha256").hexdigest()}


def preview_records(output, library):
    fixtures, runtime = {}, None
    for line in output.decode("utf-8").splitlines():
        kind, _, payload = line.partition(" ")
        record = json.loads(payload)
        if not isinstance(record, dict):
            raise ValueError("invalid smoke record")
        if kind == "PREVIEW_PDFIUM_RUNTIME" and runtime is None:
            require_runtime(record, library)
            runtime = {"required": True, "matched_staged_library": True}
        elif kind == "PREVIEW_PDF_FIXTURE":
            name, digest = record.get("fixture"), record.get("rgb_sha256")
            dimensions = (record.get("width"), record.get("height"))
            if (not isinstance(name, str) or name not in FIXTURES or name in fixtures
                    or not all(type(value) is int for value in dimensions)
                    or dimensions != FIXTURES[name] or not isinstance(digest, str)
                    or not re.fullmatch(r"[0-9a-f]{64}", digest)):
                raise ValueError("invalid fixture evidence")
            fixtures[name] = {"width": dimensions[0], "height": dimensions[1], "rgb_sha256": digest}
        else:
            raise ValueError("unexpected smoke record")
    if runtime is None or fixtures.keys() != FIXTURES.keys():
        raise ValueError("missing runtime or fixture evidence")
    return {"runtime": runtime, "fixtures": fixtures}


def run_gate(smoke_dir, request):
    stage = "request"
    report = {"schema": 1, "release": RELEASE, "scope": SCOPE, "status": "failed"}
    try:
        request = Path(request)
        if request.is_symlink() or not request.is_file() or request.read_bytes() != b"8193":
            raise ValueError("invalid compatibility request marker")
        stage = "setup"
        if sys.platform not in PLATFORMS:
            raise ValueError("unsupported platform")
        filename, libname, member_names, exe = PLATFORMS[sys.platform]
        executable = smoke_dir / exe
        # This PDF-only smoke needs no FFmpeg/toolchain DLL closure or inherited
        # search-path overrides. On Windows preserve the OS root for loading.
        system = {key: value for key, value in os.environ.items()
                  if key.upper() in {"SYSTEMROOT", "WINDIR"}}
        tools = {**system, "PATH": os.environ.get("PATH", os.defpath)}
        with tempfile.TemporaryDirectory(prefix="iris-pdfium-8193-", dir=os.getenv("RUNNER_TEMP")) as tmp:
            work = Path(tmp).resolve()
            scratch = {key: str(work) for key in ("TEMP", "TMP", "TMPDIR")}
            archive, library = work / filename, work / libname
            stage = "pin"
            report["asset"] = download_pinned(archive, work, {**tools, **scratch})
            stage = "attestation"
            token = os.getenv("GH_TOKEN", "").strip()
            if not token:
                raise ValueError("missing verifier token")
            attest(archive, environ={**tools, **scratch, "GH_TOKEN": token})
            report["attestation"] = {"verified": True, "repo": REPO, "predicate": PREDICATE,
                                     "signer_workflow": SIGNER_WORKFLOW, "source_ref": SOURCE_REF,
                                     "source_digest": SOURCE_COMMIT}
            stage = "staging"
            report["library"] = stage_library(archive, library, member_names)
            smoke = work / exe
            shutil.copy2(executable, smoke)
            stage = "preview"
            output = capped_output([smoke, "--compatibility"], MAX_SMOKE_BYTES, 60, cwd=work,
                                   env={**system, **scratch, RUNTIME_ENV: str(library)})
            report["preview"] = preview_records(output, library)
            stage = "cleanup"
        report["status"] = "passed"
    except (OSError, ValueError, KeyError, RuntimeError, EOFError, tarfile.TarError, subprocess.SubprocessError):
        report["failure_stage"] = stage
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--request", required=True, type=Path)
    parser.add_argument("--smoke-dir", required=True, type=Path)
    args = parser.parse_args()
    report = run_gate(args.smoke_dir, args.request)
    serialized = json.dumps(report, separators=(",", ":")) + "\n"
    if len(serialized.encode("utf-8")) > MAX_REPORT_BYTES:
        print('{"status":"failed","failure_stage":"report-bound"}')
        return 1
    sys.stdout.write(serialized)
    return int(report["status"] != "passed")


if __name__ == "__main__":
    sys.exit(main())
