"""Opt-in and smoke-output contract shared by the FFmpeg point-release gates."""
import os
import re
import stat

CANDIDATE_VERSION = "8.1.4"
MARKER = "ffmpeg-8.1.4-compatibility.request"
MAX_CLIP_BYTES = 1024 * 1024
MAX_REPORT_BYTES = 64 * 1024
MP4_MPEG4_FIXTURE = "crates/thumb-preview/tests/fixtures/red-blue-32x16.mp4"
# Synthetic MPEG-2 AVI exercises the decoder under review. Windows vcpkg
# builds omit the ffmpeg CLI, so keep its input with the shared fixtures.
MPEG2_AVI_FIXTURE = "crates/thumb-preview/tests/fixtures/mpeg2-32x24.avi"
FIXTURE_PATHS = {"mp4_mpeg4": MP4_MPEG4_FIXTURE, "mpeg2_avi": MPEG2_AVI_FIXTURE}
SYNTHETIC_CLIPS = {
    "baseline": (64, 48),
    "odd_width": (65, 49),
    "odd_yuv420": (65, 49),
    "mp4_mpeg4": (32, 16),
    "mpeg2_avi": (32, 24),
}
# FFmpeg 8.1.4 changes the odd-width YUV-to-RGB last-pixel path. Record that
# thumbnail comparison for review instead of treating the change as a
# compatibility failure; decoding and output dimensions remain required.
OBSERVATION_ONLY_CLIPS = frozenset({"odd_yuv420"})
PREVIEW_COMPARISON_STAGES = {
    "baseline": "baseline synthetic preview comparison",
    "odd_width": "odd-width BGR preview comparison",
    "odd_yuv420": "odd-width YUV420 preview observation",
    "mp4_mpeg4": "MP4/MOV demux preview comparison",
    "mpeg2_avi": "MPEG-2 AVI preview comparison",
}


def preview_comparison(name, production, candidate):
    """Return the observed relation and any failure under the comparison policy."""
    equal = production == candidate
    required = name not in OBSERVATION_ONLY_CLIPS
    result = {"jpeg_output_equal": equal, "equality_required": required}
    if required and not equal:
        return result, f"candidate {name} preview output differs from production"
    if not required and (production["width"], production["height"]) != \
            (candidate["width"], candidate["height"]):
        return result, "candidate odd-width YUV420 preview dimensions changed"
    return result, None


def requested(root, env, version=CANDIDATE_VERSION):
    if env.get("GITHUB_EVENT_NAME") != "workflow_dispatch" or env.get("GITHUB_REF") != "refs/heads/mizu":
        return False
    if version != CANDIDATE_VERSION:
        raise ValueError("candidate policy version does not match the one-shot marker")
    path = root / MARKER
    token = version.encode("ascii")
    message = f"{MARKER} must be a regular non-symlink file containing exactly {version}"
    nofollow = getattr(os, "O_NOFOLLOW", 0)
    # Windows has no O_NOFOLLOW. Reject reparse points before opening and
    # bind the open file to the checked directory entry, reading binary bytes.
    def regular(entry):
        return stat.S_ISREG(entry.st_mode) and not (
            getattr(entry, "st_file_attributes", 0) & stat.FILE_ATTRIBUTE_REPARSE_POINT)

    try:
        before = None if nofollow else path.lstat()
        if before is not None and not regular(before):
            raise ValueError(message)
        fd = os.open(path, os.O_RDONLY | nofollow |
                     getattr(os, "O_NONBLOCK", 0) | getattr(os, "O_BINARY", 0))
    except FileNotFoundError:
        return False
    try:
        opened = os.fstat(fd)
        if not regular(opened):
            raise ValueError(message)
        if before is not None:
            after = path.lstat()
            if not (regular(after) and os.path.samestat(before, opened) and os.path.samestat(after, opened)):
                raise ValueError(message)
        if os.read(fd, len(token) + 1) != token:
            raise ValueError(message)
    finally:
        os.close(fd)
    return True


def preview_identity(output):
    pattern = r"Video smoke passed: (\d+)x(\d+), (\d+) bytes, sha256=([0-9a-f]{64})"
    matches = [match for line in output.splitlines() if (match := re.fullmatch(pattern, line))]
    if len(matches) != 1:
        raise ValueError("malformed Iris video preview smoke output")
    match = matches[0]
    return dict(width=int(match[1]), height=int(match[2]), bytes=int(match[3]), sha256=match[4])
