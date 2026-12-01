#!/usr/bin/env python3
"""Compare PDFium 8193 to the shipped 8138 runtime; report RGB differences."""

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
    ASSETS, MAX_BYTES, PREDICATE, PREDICATE_LIMIT, RELEASE, RELEASE_URL, REPO, SIGNER_WORKFLOW,
    SOURCE_COMMIT, SOURCE_REF, attest, download_command,
)
from pdfium_smoke import RUNTIME_ENV, require_runtime

SCRIPTS = Path(__file__).resolve().parent
BASELINE_PROFILE = "8138"
BASELINE_RELEASE = f"chromium/{BASELINE_PROFILE}"
PLATFORMS = {
    "linux": ("pdfium-linux-x64.tgz", "libpdfium.so", ("lib/libpdfium.so",), "pdf_thumbnail_smoke"),
    "win32": ("pdfium-win-x64.tgz", "pdfium.dll", ("bin/pdfium.dll", "pdfium.dll"), "pdf_thumbnail_smoke.exe"),
}
FIXTURES = {"nonuniform": (256, 256), "soft-mask": (256, 128)}
MAX_SMOKE_BYTES = 16_384
MAX_PIN_BYTES = 8192
MAX_REPORT_BYTES = 4096
MAX_STAGE_FILE_BYTES = 64 * 1024 * 1024
SCOPE = ("PDF preview compatibility only; not a parity or release-readiness claim. "
         f"RGB hash differences are report-only. {PREDICATE_LIMIT}")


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


def asset_record(name, size, digest):
    if (not isinstance(name, str) or not 0 < len(name) <= 128
            or type(size) is not int or not 0 < size <= MAX_BYTES
            or not isinstance(digest, str) or not re.fullmatch(r"[0-9a-f]{64}", digest)):
        raise ValueError("invalid pinned asset record")
    return {"name": name, "bytes": size, "sha256": digest}


def download_pinned(archive, url, size, digest, env):
    record = asset_record(archive.name, size, digest)
    body = capped_output(download_command(url, "-", size), size, 50, cwd=archive.parent, env=env)
    if len(body) != size or hashlib.sha256(body).hexdigest() != digest:
        raise ValueError("archive size or SHA-256 mismatch")
    archive.write_bytes(body)
    return record


def stage_library(archive, library, names):
    """Copy only one regular runtime member to a caller-selected filename."""
    with tarfile.open(archive, "r:gz") as tar:
        members = [member for member in tar if member.name in names]
        if len(members) != 1:
            raise ValueError("expected one native library member")
        member = members[0]
        if not member.isreg() or member.issparse() or not 0 < member.size <= MAX_STAGE_FILE_BYTES:
            raise ValueError("invalid native library member")
        with tar.extractfile(member) as source, library.open("xb") as out:
            shutil.copyfileobj(source, out)


def stage_baseline(work, filename, libname, member_names, env):
    if sys.platform == "linux":
        appdir = work / "appdir"
        # Keep the production helper and its pins authoritative. The process-group
        # timeout and per-file limit also bound curl versions without a streaming cap.
        subprocess.run([
            "timeout", "--kill-after=5s", "60s", "bash", "-c",
            'ulimit -f "$1" && exec "$2" "$3"', "stage-pdfium",
            str(MAX_STAGE_FILE_BYTES // 1024), SCRIPTS / "fetch-pdfium-runtime.sh", appdir,
        ], check=True, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            cwd=work, env={**env, "HOME": str(work), "CURL_HOME": str(work),
                           "IRIS_PDFIUM_PROFILE": BASELINE_PROFILE,
                           "IRIS_PDFIUM_CACHE_DIR": str(work / "cache"),
                           "IRIS_PDFIUM_FETCH_RETRIES": "0"})
        provenance_path = appdir / "usr/share/doc/iris/pdfium/PROVENANCE.json"
        if (provenance_path.is_symlink() or not provenance_path.is_file()
                or provenance_path.stat().st_size > MAX_PIN_BYTES):
            raise ValueError("missing or oversized baseline provenance record")
        provenance = json.loads(provenance_path.read_bytes())
        archive_pin = provenance.get("archive") if isinstance(provenance, dict) else None
        if not isinstance(archive_pin, dict):
            raise ValueError("missing baseline asset pin")
        record = asset_record(archive_pin.get("asset"), archive_pin.get("bytes"), archive_pin.get("sha256"))
        if record["name"] != filename:
            raise ValueError("unexpected baseline asset")
        return appdir / "usr/lib/iris" / libname, record

    pin = json.loads(capped_output([sys.executable, SCRIPTS / "windows-ffmpeg-source.py", "pdfium"],
                                  MAX_PIN_BYTES, 10, cwd=work, env=env))
    expected_url = f"https://github.com/{REPO}/releases/download/{BASELINE_RELEASE}/{filename}"
    if (not isinstance(pin, dict) or pin.get("release") != BASELINE_RELEASE or pin.get("asset") != filename
            or pin.get("url") != expected_url):
        raise ValueError("invalid baseline pin")
    record = asset_record(pin.get("asset"), pin.get("bytes"), pin.get("sha256"))
    archive, library = work / filename, work / libname
    download_pinned(archive, pin["url"], record["bytes"], record["sha256"], env)
    stage_library(archive, library, member_names)
    return library, record


def library_record(library):
    if library.is_symlink() or not library.is_file():
        raise ValueError("invalid staged library")
    size = library.stat().st_size
    if not 0 < size <= MAX_STAGE_FILE_BYTES:
        raise ValueError("invalid staged library size")
    with library.open("rb") as source:
        return {"name": library.name, "bytes": size, "sha256": hashlib.file_digest(source, "sha256").hexdigest()}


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


def scratch_env(work):
    return {key: str(work) for key in ("TEMP", "TMP", "TMPDIR")}


def smoke_preview(smoke, library, work, system):
    # The exact-library gate restricts the loader's normal search paths; include the staged directory.
    output = capped_output([smoke, "--compatibility"], MAX_SMOKE_BYTES, 60, cwd=library.parent,
                           env={**system, **scratch_env(work), RUNTIME_ENV: str(library)})
    return preview_records(output, library)


def run_gate(smoke_dir, request):
    stage = "request"
    report = {"schema": 2, "release": RELEASE, "scope": SCOPE, "status": "failed"}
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
            candidate = work / "candidate"
            candidate.mkdir()
            archive, library = candidate / filename, candidate / libname
            candidate_env = {**tools, **scratch_env(candidate)}
            stage = "pin"
            report["asset"] = download_pinned(archive, RELEASE_URL + filename, *ASSETS[filename], candidate_env)
            stage = "attestation"
            token = os.getenv("GH_TOKEN", "").strip()
            if not token:
                raise ValueError("missing verifier token")
            attest(archive, environ={**candidate_env, "GH_TOKEN": token})
            report["attestation"] = {"verified": True, "repo": REPO, "predicate": PREDICATE,
                                     "signer_workflow": SIGNER_WORKFLOW, "source_ref": SOURCE_REF,
                                     "source_digest": SOURCE_COMMIT}
            stage = "staging"
            stage_library(archive, library, member_names)
            report["library"] = library_record(library)
            smoke = work / exe
            shutil.copy2(executable, smoke)
            stage = "preview"
            candidate_preview = smoke_preview(smoke, library, candidate, system)
            report["preview"] = candidate_preview

            stage = "baseline-staging"
            baseline = work / "baseline"
            baseline.mkdir()
            base_library, base_asset = stage_baseline(
                baseline, filename, libname, member_names, {**tools, **scratch_env(baseline)})
            report["baseline"] = {"release": BASELINE_RELEASE, "asset": base_asset,
                                  "attestation_rechecked": False, "library": library_record(base_library)}
            stage = "baseline-preview"
            base_preview = smoke_preview(smoke, base_library, baseline, system)
            report["baseline"]["preview"] = base_preview
            report["rgb_equal"] = {
                name: base_preview["fixtures"][name]["rgb_sha256"] == candidate_preview["fixtures"][name]["rgb_sha256"]
                for name in FIXTURES
            }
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
