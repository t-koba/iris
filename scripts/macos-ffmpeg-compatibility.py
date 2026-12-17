#!/usr/bin/env python3
"""Compare the pinned macOS FFmpeg runtimes with Iris's video thumbnail smoke."""
import argparse
import importlib.util
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
from tempfile import TemporaryDirectory

sys.dont_write_bytecode = True
from ffmpeg_compatibility import (MAX_CLIP_BYTES, MAX_REPORT_BYTES,
                                  MP4_MPEG4_FIXTURE, PREVIEW_COMPARISON_STAGES,
                                  SYNTHETIC_CLIPS, preview_comparison, requested,
                                  preview_identity)

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("macos_ffmpeg", ROOT / "scripts/macos-ffmpeg.py")
mac = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mac)
require, digest = mac.require, mac.digest


def checkout_sha():
    head = mac.run("git", "-C", ROOT, "rev-parse", "HEAD")
    require(head == os.environ.get("GITHUB_SHA"), "checkout does not match dispatch SHA")
    return head


def closure_report(edges, paths):
    # Keep the resolved graph, not temporary absolute install names or redundant
    # edges. Library micro versions and file hashes are recorded separately.
    names = {path: name for name, path in paths.items()}
    graph = {}
    for loader, _, target in edges:
        deps = graph.setdefault(names.get(loader, loader.name), {})
        if isinstance(target, Path):
            name = names[target]
            deps[name] = {"bundled": name}
        else:
            deps[target["system"]] = target
    return graph


def check_executable(executable, paths, sdk, required):
    edges = mac.closure(executable, paths.values(), sdk)
    require({paths[name] for name in required} <= {t for _, _, t in edges if isinstance(t, Path)},
            f"{executable.name} is not linked to its pinned FFmpeg runtime")
    return closure_report(edges, paths)


def build_and_smoke(own, clips, sdk, candidate, report):
    kind = "candidate" if candidate else "production"
    prefix, target = own / "ffmpeg", own / "target"
    report["stage"] = kind + " FFmpeg build and verification"
    try:
        mac.build(prefix, sdk, candidate=candidate)
    finally:
        if (own / "gnupg").is_dir():
            mac.run("gpgconf", "--homedir", own / "gnupg", "--kill", "gpg-agent")
    paths, _, manifest = mac.verify_prefix(prefix, candidate=candidate)
    records = {row["library"]: row for row in manifest["runtime"]}
    require({name: row["sha256"] for name, row in records.items()} == manifest["libraries"],
            "runtime identity does not match verified dylibs")
    libraries = {name: records[path.name] for name, path in paths.items()}
    for row in libraries.values():
        require(int(row["library"].split(".")[1]) == row["version"][0], "dylib name does not match ABI major")
    native = closure_report((edge for path in paths.values()
                             for edge in mac.closure(path, paths.values(), sdk)), paths)
    env = dict(mac.preview_env(prefix, target, report["source_sha"]), SDKROOT=str(sdk),
               CARGO_HOME=str(own.parent / "cargo"), TMPDIR=str(own / "tmp"))
    if not candidate:
        report["stage"] = "synthetic clip generation"
        generator = prefix / "bin/ffmpeg"
        check_executable(generator, paths, sdk, ("avcodec", "avformat", "avfilter"))
        report["clips"] = {}
        for name, (width, height) in SYNTHETIC_CLIPS.items():
            clip = clips[name]
            if name == "mp4_mpeg4":
                clip.write_bytes((ROOT / MP4_MPEG4_FIXTURE).read_bytes())
            else:
                if name == "baseline":
                    source, encoder = "testsrc2", ("-c:v", "mpeg4")
                elif name == "odd_width":
                    source, encoder = "testsrc", ("-c:v", "rawvideo", "-pix_fmt", "bgr24")
                elif name == "odd_yuv420":
                    source, encoder = "testsrc", ("-vf", "format=yuv420p", "-c:v", "rawvideo",
                                                    "-pix_fmt", "yuv420p")
                else:
                    raise ValueError(f"unknown synthetic clip: {name}")
                mac.run(generator, "-nostdin", "-v", "error", "-f", "lavfi", "-i",
                        f"{source}=size={width}x{height}:rate=4", "-frames:v", "4", *encoder,
                        "-threads", "1", "-fflags", "+bitexact", "-flags:v", "+bitexact",
                        "-an", "-fs", str(MAX_CLIP_BYTES), clip, cwd=own, env=env)
            size = clip.stat().st_size
            require(0 < size < MAX_CLIP_BYTES, "synthetic clip exceeded its byte budget or is empty")
            report["clips"][name] = dict(bytes=size, sha256=digest(clip))

    report["stage"] = kind + " Iris video thumbnail smoke"
    binary = mac.build_preview(env, "video_thumbnail_smoke")
    closure = check_executable(binary, paths, sdk, ("avcodec", "avformat", "avutil", "swscale"))
    binary_sha = digest(binary)
    previews = {}
    for name, clip in clips.items():
        expected = report["clips"][name]["sha256"]
        require(digest(clip) == expected, "synthetic clip changed before preview smoke")
        previews[name] = preview_identity(mac.run(binary, clip, cwd=own, env=env))
        require(digest(clip) == expected, "synthetic clip changed during preview smoke")
    require(digest(binary) == binary_sha and {path.name: digest(path) for path in paths.values()} == manifest["libraries"],
            "verified smoke or runtime bytes changed")
    return dict(policy=manifest["policy"], signature_verified=True, tools=manifest["tools"],
                static_liblzma_sha256=manifest["liblzma"]["static_archive_sha256"],
                libraries=libraries, closure=native,
                smoke=dict(binary_sha256=binary_sha, previews=previews, closure=closure))


def abi_and_closure(result):
    return ({name: row["version"][:2] for name, row in result["libraries"].items()},
            result["closure"], result["smoke"]["closure"])


def compare(output, sha):
    report = dict(schema=1, platform="macos", source_sha=sha, status="failed", stage="native environment")
    try:
        require(sys.platform == "darwin", "native macOS required")
        require(not any(k.startswith("DYLD_") for k in os.environ), "ambient DYLD overrides forbidden")
        sdk = Path(mac.run("xcrun", "--sdk", "macosx", "--show-sdk-path")).resolve()
        mac.REDACTIONS[str(sdk)] = "<sdk>"
        with TemporaryDirectory(prefix="iris-ffmpeg-", dir=os.environ["RUNNER_TEMP"]) as tmp:
            work = Path(tmp).resolve()
            mac.REDACTIONS[str(work)] = "<temporary>"
            report["stage"] = "locked Rust inputs"
            mac.run("cargo", "fetch", "--locked", cwd=ROOT,
                    env=dict(os.environ, CARGO_HOME=str(work / "cargo"), TMPDIR=str(work)),
                    seconds=mac.setting("IRIS_FFMPEG_FETCH_SECONDS", 300))
            clips = {name: work / f"{name}.{'mp4' if name == 'mp4_mpeg4' else 'avi'}"
                     for name in SYNTHETIC_CLIPS}
            for candidate_build, kind in ((False, "production"), (True, "candidate")):
                with TemporaryDirectory(prefix=kind + "-", dir=work) as scratch:
                    report[kind] = build_and_smoke(Path(scratch), clips, sdk, candidate_build, report)
            production, candidate = report["production"], report["candidate"]
            report["stage"] = "ABI and dependency closure comparison"
            require(abi_and_closure(production) == abi_and_closure(candidate), "ABI or Mach-O dependency closure changed")
            report["preview_comparison"] = {}
            for name in SYNTHETIC_CLIPS:
                report["stage"] = PREVIEW_COMPARISON_STAGES[name]
                comparison, error = preview_comparison(
                    name, production["smoke"]["previews"][name], candidate["smoke"]["previews"][name])
                report["preview_comparison"][name] = comparison
                require(error is None, error or "preview comparison failed")
            report["stage"] = "temporary directory cleanup"
        report["status"] = "passed"
        del report["stage"]
    except (OSError, KeyError, ValueError, subprocess.SubprocessError) as error:
        print(f"FFmpeg compatibility failed during {report['stage']}: {mac.clean(str(error))}", file=sys.stderr)

    data = (json.dumps(report, sort_keys=True, separators=(",", ":")) + "\n").encode()
    if len(data) > MAX_REPORT_BYTES:
        report = dict(schema=1, platform="macos", source_sha=sha, status="failed", stage="report exceeds byte budget")
        data = (json.dumps(report, sort_keys=True) + "\n").encode()
        print("FFmpeg compatibility report exceeds its byte budget", file=sys.stderr)
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_bytes(data)
    return int(report["status"] != "passed")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--report", type=Path, help="run the comparison; otherwise only check the opt-in")
    args = parser.parse_args()
    try:
        enabled = requested(ROOT, os.environ, mac.common.candidate_policy()["version"])
        sha = checkout_sha() if enabled else None
    except (OSError, ValueError) as error:
        parser.error(mac.clean(str(error)))
    if args.report is None:
        print("true" if enabled else "false")
        return 0
    if not enabled:
        parser.error("compatibility gate is not enabled for this checkout and event")
    return compare(args.report, sha)


if __name__ == "__main__":
    def interrupted(signum, frame):
        raise InterruptedError("FFmpeg compatibility interrupted")

    signal.signal(signal.SIGTERM, interrupted)
    sys.exit(main())
