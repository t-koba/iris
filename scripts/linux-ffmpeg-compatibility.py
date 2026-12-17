#!/usr/bin/env python3
"""Compare pinned Linux FFmpeg runtimes using Iris's video thumbnail smoke."""
import argparse
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
from tempfile import TemporaryDirectory

sys.dont_write_bytecode = True
from ffmpeg_compatibility import (MARKER, MAX_CLIP_BYTES, MAX_REPORT_BYTES,
                                  MP4_MPEG4_FIXTURE, PREVIEW_COMPARISON_STAGES,
                                  SYNTHETIC_CLIPS, preview_comparison, requested,
                                  preview_identity)

ROOT = Path(__file__).resolve().parents[1]
FFMPEG = runpy.run_path(str(ROOT / "scripts/linux-ffmpeg.py"))
require = FFMPEG["require"]
digest = FFMPEG["digest"]


def native_report(libdir, manifest):
    libraries = manifest["libraries"]
    runtimes = {row["library"]: row for row in manifest["runtime"]}
    files, aliases = {}, set()
    for name, row in runtimes.items():
        major, minor, micro = row["version"]
        unversioned = name.rsplit(".", 1)[0]
        require(name == f"{unversioned}.{major}", f"SONAME/version mismatch: {name}")
        files[name] = libdir / f"{name}.{minor}.{micro}"
        for alias in (unversioned, name):
            aliases.add(alias)
            require("target" in libraries[alias] and (libdir / alias).resolve() == files[name],
                    f"incorrect ELF alias: {alias}")
    expected = aliases | {path.name for path in files.values()}
    require({path.name for path in libdir.glob("*.so*")} == expected, "unexpected shared library inventory")
    for name, row in runtimes.items():
        for dep, details in row["dependencies"].items():
            if "bundled" in details:
                require(dep in files and (libdir / details["bundled"]).resolve() == files[dep],
                        f"{name} resolves an unexpected FFmpeg dependency: {dep}")
    return files, {name: dict(row, sha256=libraries[files[name].name]["sha256"])
                   for name, row in runtimes.items()}


def executable_closure(binary, files):
    closure = FFMPEG["resolution"](binary)
    ffmpeg = []
    for name, path in closure.items():
        if name.startswith(("libav", "libswscale", "libswresample")):
            require(name in files and Path(path).resolve() == files[name],
                    f"{binary.name} resolves an unexpected FFmpeg library: {name}")
            ffmpeg.append(name)
    require({"libavcodec", "libavformat", "libavutil", "libswscale"}
            <= {name.split(".so.", 1)[0] for name in ffmpeg},
            f"missing FFmpeg dependencies: {binary.name}")
    return dict(ffmpeg=sorted(ffmpeg), system={name: FFMPEG["system_dependency"](closure[name])
                                      for name in sorted(closure.keys() - set(ffmpeg))})


def build_and_smoke(work, clips, env, candidate, report):
    kind = "candidate" if candidate else "production"
    with TemporaryDirectory(prefix=kind[0] + "-", dir=work) as tmp:
        path = Path(tmp)
        prefix, target = path / "ffmpeg", path / "target"
        libdir = prefix / "lib"
        report["stage"] = kind + " FFmpeg build and verification"
        subprocess.run([ROOT / "scripts/build-linux-ffmpeg.sh", *(["--candidate"] if candidate else [])],
                       env=dict(env, IRIS_FFMPEG_PREFIX=str(prefix)), check=True)
        # The builder records and revalidates each fresh install in its own process:
        # loading two builds with the same SONAME in this process could mix them.
        manifest = json.loads((prefix / "share/iris-ffmpeg/manifest.json").read_text())
        policy = FFMPEG["candidate_policy"]() if candidate else FFMPEG["POLICY"]
        require(manifest["policy"] == policy and manifest["signature_verified"] is True,
                f"missing fresh verified {kind} runtime")
        files, libraries = native_report(libdir, manifest)
        if not candidate:
            report["stage"] = "synthetic clip generation"
            generator = prefix / "bin/ffmpeg"
            FFMPEG["run"]("patchelf", "--set-rpath", str(libdir), str(generator))
            executable_closure(generator, files)
            report["clips"] = {}
            for name, (width, height) in SYNTHETIC_CLIPS.items():
                clip = clips[name]
                if name == "mp4_mpeg4":
                    clip.write_bytes((ROOT / MP4_MPEG4_FIXTURE).read_bytes())
                else:
                    if name == "baseline":
                        source, encoder = "testsrc2", ["-c:v", "mpeg4"]
                    elif name == "odd_width":
                        source, encoder = "testsrc", ["-c:v", "rawvideo", "-pix_fmt", "bgr24"]
                    elif name == "odd_yuv420":
                        source, encoder = "testsrc", ["-vf", "format=yuv420p", "-c:v", "rawvideo",
                                                       "-pix_fmt", "yuv420p"]
                    else:
                        raise ValueError(f"unknown synthetic clip: {name}")
                    subprocess.run([generator, "-nostdin", "-v", "error", "-f", "lavfi", "-i",
                                    f"{source}=size={width}x{height}:rate=4", "-frames:v", "4",
                                    "-fs", str(MAX_CLIP_BYTES), *encoder, "-an", clip],
                                   env=env, check=True, timeout=30)
                size = clip.stat().st_size
                require(0 < size < MAX_CLIP_BYTES, "synthetic clip exceeded its byte budget or is empty")
                report["clips"][name] = dict(bytes=size, sha256=digest(clip))
        report["stage"] = kind + " Iris video thumbnail smoke"
        pkgconfig = str(libdir / "pkgconfig")
        subprocess.run(["cargo", "build", "--release", "-p", "iris-thumb-preview", "--example",
                        "video_thumbnail_smoke", "--locked", "--offline"], cwd=ROOT, check=True,
                       env=dict(env, CARGO_TARGET_DIR=str(target), FFMPEG_DIR=str(prefix),
                                PKG_CONFIG_LIBDIR=pkgconfig, PKG_CONFIG_PATH=pkgconfig))
        binary = target / "release/examples/video_thumbnail_smoke"
        FFMPEG["run"]("patchelf", "--set-rpath", str(libdir), str(binary))
        closure = executable_closure(binary, files)
        previews = {}
        for name, clip in clips.items():
            expected = report["clips"][name]["sha256"]
            require(digest(clip) == expected, "synthetic clip changed before preview smoke")
            smoke = subprocess.run([binary, clip], env=env, check=True, timeout=30,
                                   capture_output=True, text=True)
            previews[name] = preview_identity(smoke.stdout)
            require(digest(clip) == expected, "synthetic clip changed during preview smoke")
        source = {key: policy[key] for key in ("version", "url", "sha256", "signature_url", "key_url", "fingerprint")}
        return dict(source=source, signature_verified=True, libraries=libraries,
                    smoke=dict(status="passed", binary_sha256=digest(binary),
                               previews=previews, closure=closure))


def abi_and_closure(result):
    # A point release may change a micro version and DSO bytes, but neither
    # its ABI family nor its resolved dependency identities may drift.
    libraries = {name: (row["version"][:2], {dep: "bundled" if "bundled" in identity else identity
                                             for dep, identity in row["dependencies"].items()})
                 for name, row in result["libraries"].items()}
    return libraries, result["smoke"]["closure"]


def compare(output):
    report = dict(schema=1, platform="linux", status="failed", stage="checkout identity")
    try:
        sha = FFMPEG["run"]("git", "-C", str(ROOT), "rev-parse", "HEAD")
        require(sha == os.environ.get("GITHUB_SHA"), "checkout does not match dispatch SHA")
        report["source_sha"] = sha
        report["stage"] = "locked Rust inputs"
        with TemporaryDirectory(prefix="iris-ff-", dir=os.environ["RUNNER_TEMP"]) as tmp:
            work = Path(tmp)
            env = {k: v for k, v in os.environ.items() if not k.startswith("LD_")}
            env.update(CARGO_HOME=str(work / "cargo"), TMPDIR=tmp)
            subprocess.run(["cargo", "fetch", "--locked"], cwd=ROOT, env=env, check=True)
            clips = {name: work / f"{name}.{'mp4' if name == 'mp4_mpeg4' else 'avi'}"
                     for name in SYNTHETIC_CLIPS}
            for candidate, key in ((False, "production"), (True, "candidate")):
                report[key] = build_and_smoke(work, clips, env, candidate, report)
            report["stage"] = "ABI and dependency closure comparison"
            require(abi_and_closure(report["production"]) == abi_and_closure(report["candidate"]),
                    "candidate ABI or dependency closure differs from production")
            report["preview_comparison"] = {}
            for name in SYNTHETIC_CLIPS:
                report["stage"] = PREVIEW_COMPARISON_STAGES[name]
                comparison, error = preview_comparison(
                    name, report["production"]["smoke"]["previews"][name],
                    report["candidate"]["smoke"]["previews"][name])
                report["preview_comparison"][name] = comparison
                require(error is None, error or "preview comparison failed")
            report["stage"] = "temporary directory cleanup"
        del report["stage"]
        report["status"] = "passed"
    except (OSError, KeyError, ValueError, subprocess.SubprocessError) as error:
        print(f"FFmpeg compatibility failed during {report['stage']}: {error}", file=sys.stderr)
    metadata = json.dumps(report, sort_keys=True) + "\n"
    require(len(metadata.encode()) <= MAX_REPORT_BYTES, "compatibility report exceeds its byte budget")
    output.write_text(metadata)
    return int(report["status"] != "passed")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--report", type=Path, help="run the comparison; otherwise only check the opt-in")
    args = parser.parse_args()
    try:
        enabled = requested(ROOT, os.environ, FFMPEG["candidate_policy"]()["version"])
    except (OSError, ValueError) as error:
        parser.error(str(error))
    if args.report is None:
        print("true" if enabled else "false")
        return 0
    if not enabled:
        parser.error("compatibility gate is not enabled for this checkout and event")
    return compare(args.report)


if __name__ == "__main__":
    sys.exit(main())
