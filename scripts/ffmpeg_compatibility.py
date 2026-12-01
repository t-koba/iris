"""Opt-in and smoke-output contract shared by the FFmpeg point-release gates."""
import os
import re
import stat

CANDIDATE_VERSION = "8.1.4"
MARKER = "ffmpeg-8.1.4-compatibility.request"
MAX_CLIP_BYTES = 1024 * 1024
MAX_REPORT_BYTES = 64 * 1024


def requested(root, env, version=CANDIDATE_VERSION):
    if env.get("GITHUB_EVENT_NAME") != "workflow_dispatch" or env.get("GITHUB_REF") != "refs/heads/mizu":
        return False
    if version != CANDIDATE_VERSION:
        raise ValueError("candidate policy version does not match the one-shot marker")
    try:
        fd = os.open(root / MARKER, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except FileNotFoundError:
        return False
    try:
        token = version.encode("ascii")
        if not stat.S_ISREG(os.fstat(fd).st_mode) or os.read(fd, len(token) + 1) != token:
            raise ValueError(f"{MARKER} must be a regular non-symlink file containing exactly {token.decode()}")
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
