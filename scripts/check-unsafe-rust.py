#!/usr/bin/env python3
"""Audit Rust unsafe tokens without mistaking comments or literals for code."""

from __future__ import annotations

import re
import sys
from pathlib import Path

# Every first-party Rust source root is scanned; keep this list in sync with new roots.
AUDIT_ROOTS = ("crates", "prototype/windows-ffmpeg/preview-smoke/src")

# Reviewed low-level boundaries only: filesystem/handle operations (including
# LocalFS move-pin and Windows thumbnail enumeration),
# Cloud Files placeholder probing, preview ABIs, the block ABI facade, macOS menu
# bridge, and installed-smoke module discovery. The video boundary keeps
# AVFrame.format raw; PDF smoke uses Win32 module-path queries. Adding a file
# requires review.
ALLOWED_FILES = frozenset(
    {
        "crates/backends/src/common.rs",
        "crates/backends/src/common/windows.rs",
        "crates/backends/src/localfs/adapter/macos_listing.rs",
        # Windows directory enumeration uses a terminated drive-root probe, a
        # uniquely owned search handle, and zeroed ABI records of integer fields
        # and UTF-16 arrays. The handle moves only to the blocking reader.
        "crates/backends/src/localfs/adapter/windows_listing.rs",
        # macOS fcopyfile: one allocation, one synchronous XATTR call and
        # unconditional free of that state, all on the same thread.
        "crates/backends/src/localfs/verified_move.rs",
        "crates/backends/src/localfs/stable_id.rs",
        "crates/backends/src/localfs/move_pin/windows.rs",
        "crates/backends/src/localfs/windows_handle_tests.rs",
        # Linux sync_file_range: owned descriptor and scalar arguments only;
        # initiates writeback, never replaces the mandatory final sync.
        "crates/platform-integration/src/copy.rs",
        # Native enumeration: Windows GetLogicalDrives (no pointers),
        # GetDriveTypeW (live terminated drive root), and WNet provider queries
        # with caller-owned buffers and range-checked returned UTF-16 pointers;
        # Darwin getfsstat count, zeroed integer records, byte-bounded fill and
        # field-local c_char byte view. No borrowed pointer escapes its record.
        "crates/platform-integration/src/mount.rs",
        # CompareStringOrdinal reads two owned UTF-16 buffers with checked lengths
        # during one synchronous UNC-prefix comparison; no pointer escapes.
        "crates/platform-integration/src/path.rs",
        "crates/thumb-preview/src/image_generic.rs",
        "crates/thumb-preview/src/pdf.rs",
        "crates/thumb-preview/src/video.rs",
        "crates/thumb-preview/examples/preview_corpus_smoke.rs",
        "crates/block-compat/src/lib.rs",
        "crates/ui-shell/src/macos_menu.rs",
        "crates/ui-shell/src/runtime/thumbnail_bridge.rs",
        "crates/ui-shell/src/runtime/cloud_files.rs",
    }
)
# Includes unsafe attributes such as #[unsafe(no_mangle)]. This is the current
# reviewed source-token baseline; growth needs explicit review. The Windows WIC
# decoder owns its COM apartment reference (decode_with_wic), which needs one
# unsafe call to CoInitializeEx and one to CoUninitialize in its guard's Drop.
# One sync_file_range call on Linux (copy.rs). The five WNet tokens cover three
# provider FFI calls, the returned NETRESOURCEW, and its bounded UTF-16 string.
# One CompareStringOrdinal call compares owned UTF-16 UNC prefix components.
# Seven Windows listing tokens cover drive-type detection, the owned search-handle
# lifecycle and Send boundary, and initialization of the Win32 output records.
MAX_UNSAFE_TOKENS = 155
UNSAFE_TOKEN = re.compile(r"(?<!r#)\bunsafe\b")
UNSAFE_CODE_ALLOW = re.compile(
    r"#\s*!?\s*\[\s*(?:cfg_attr\s*\([^]]*?\b)?"
    r"(?:allow|expect)\s*\([^]]*\b(?:r#)?unsafe_code\b"
)


def _identifier_start(char: str) -> bool:
    return char == "_" or char.isalpha()


def _identifier_continue(char: str) -> bool:
    return char == "_" or char.isalnum()


def _token_boundary(source: str, index: int) -> bool:
    return index == 0 or not _identifier_continue(source[index - 1])


def _raw_string_end(source: str, start: int) -> int | None:
    if not _token_boundary(source, start):
        return None
    if source.startswith(("br", "cr"), start):
        hashes_start = start + 2
    elif source.startswith("r", start):
        hashes_start = start + 1
    else:
        return None
    quote = hashes_start
    while quote < len(source) and source[quote] == "#":
        quote += 1
    if quote >= len(source) or source[quote] != '"':
        return None
    close = '"' + source[hashes_start:quote]
    end = source.find(close, quote + 1)
    return len(source) if end < 0 else end + len(close)


def _quoted_end(source: str, quote: int, delimiter: str) -> int:
    index = quote + 1
    while index < len(source):
        if source[index] == "\\":
            index += 2
        elif source[index] == delimiter:
            return index + 1
        else:
            index += 1
    return len(source)


def _normal_string_start(source: str, index: int) -> int | None:
    if source[index] == '"':
        return index
    if (
        source[index] in "bc"
        and index + 1 < len(source)
        and source[index + 1] == '"'
        and _token_boundary(source, index)
    ):
        return index + 1
    return None


def _char_literal_end(source: str, start: int) -> int | None:
    quote = start
    if (
        source.startswith("b'", start)
        and _token_boundary(source, start)
    ):
        quote += 1
    elif source[start] != "'":
        return None

    index = quote + 1
    if index >= len(source) or source[index] in "\r\n'":
        return None
    if source[index] == "\\":
        index += 1
        if index >= len(source):
            return None
        if source[index] == "x":
            index += 3  # x and its two hexadecimal digits
        elif source[index] == "u" and index + 1 < len(source) and source[index + 1] == "{":
            close = source.find("}", index + 2)
            if close < 0:
                return None
            index = close + 1
        else:
            index += 1  # a single-character escape
    else:
        index += 1
    return index + 1 if index < len(source) and source[index] == "'" else None


def _lifetime_end(source: str, start: int) -> int | None:
    if (
        source[start] != "'"
        or start + 1 >= len(source)
        or not _identifier_start(source[start + 1])
    ):
        return None
    index = start + 2
    while index < len(source) and _identifier_continue(source[index]):
        index += 1
    return index


def _blank(output: list[str], source: str, start: int, end: int) -> None:
    for index in range(start, end):
        if source[index] not in "\r\n":
            output[index] = " "


def code_without_comments_or_literals(source: str) -> str:
    """Preserve Rust code while blanking comments and literal contents."""
    output = list(source)
    index = 0
    while index < len(source):
        if source.startswith("//", index):
            end = source.find("\n", index)
            end = len(source) if end < 0 else end
            _blank(output, source, index, end)
            index = end
            continue

        if source.startswith("/*", index):
            end = index + 2
            depth = 1
            while end < len(source) and depth:
                if source.startswith("/*", end):
                    depth += 1
                    end += 2
                elif source.startswith("*/", end):
                    depth -= 1
                    end += 2
                else:
                    end += 1
            _blank(output, source, index, end)
            index = end
            continue

        end = _raw_string_end(source, index)
        if end is not None:
            _blank(output, source, index, end)
            index = end
            continue

        quote = _normal_string_start(source, index)
        if quote is not None:
            end = _quoted_end(source, quote, '"')
            _blank(output, source, index, end)
            index = end
            continue

        end = _char_literal_end(source, index)
        if end is not None:
            _blank(output, source, index, end)
            index = end
            continue

        end = _lifetime_end(source, index)
        if end is not None:
            _blank(output, source, index, end)
            index = end
            continue

        index += 1
    return "".join(output)


def unsafe_token_count(source: str) -> int:
    return len(UNSAFE_TOKEN.findall(code_without_comments_or_literals(source)))


def _self_test() -> None:
    cases = [
        (
            'unsafe { f() } unsafe fn f() {} unsafe impl Trait for T {} '
            'unsafe trait Marker {} unsafe extern "C" { fn call(); }',
            5,
        ),
        ('#[unsafe(no_mangle)] fn exported() {}', 1),
        (
            '// unsafe { comment }\n/* unsafe fn outer() { /* unsafe impl */ } */ '
            'let text = "unsafe { string }"; let bytes = br##"unsafe fn"##; '
            'let c_text = c"#[unsafe(attr)]";',
            0,
        ),
        ('let raw = r###"unsafe { raw text }"###; let raw_c = cr#"unsafe"#;', 0),
        ("let ch = 'u'; let escaped = '\\''; let label: &'unsafe str = value;", 0),
        ('let r#unsafe = false; let safe_name = "unsafe_code";', 0),
        ('unsafe { let text = "unsafe fn fake() {}"; /* unsafe */ }', 1),
    ]
    for source, expected in cases:
        actual = unsafe_token_count(source)
        if actual != expected:
            raise AssertionError(f"unsafe scanner self-test: expected {expected}, got {actual}: {source!r}")
    allow_cases = [
        ("#[allow(deprecated)] fn legacy() {}", False),
        ("#[allow(unsafe_code)] fn blocked() {}", True),
        ("#![allow(\n    unsafe_code,\n)]", True),
        ("#[expect(r#unsafe_code)] fn blocked() {}", True),
        ("#[cfg_attr(any(), allow(unsafe_code))] fn blocked() {}", True),
        ("#[cfg_attr(any(), doc = \"ignored\", allow(unsafe_code))] fn blocked() {}", True),
        ("#[cfg_attr(all(), cfg_attr(any(), doc = \"ignored\", expect(r#unsafe_code)))] fn blocked() {}", True),
        ("#[cfg_attr(all(), cfg_attr(any(), expect(r#unsafe_code)))] fn blocked() {}", True),
        ('// #[allow(unsafe_code)]\nlet text = "#![allow(unsafe_code)]";', False),
    ]
    for source, expected in allow_cases:
        actual = bool(UNSAFE_CODE_ALLOW.search(code_without_comments_or_literals(source)))
        if actual != expected:
            raise AssertionError(
                f"unsafe allow self-test: expected {expected}, got {actual}: {source!r}"
            )


def audit(roots: list[Path]) -> int:
    repo_root = Path(__file__).resolve().parents[1]
    files_with_unsafe: dict[str, int] = {}
    paths = {path for root in roots for path in root.rglob("*.rs")}
    for path in sorted(paths):
        source = path.read_text(encoding="utf-8")
        code = code_without_comments_or_literals(source)
        relative_path = path.relative_to(repo_root).as_posix()
        if UNSAFE_CODE_ALLOW.search(code):
            print(f"unsafe-code lint suppression found in: {relative_path}", file=sys.stderr)
            return 1
        count = len(UNSAFE_TOKEN.findall(code))
        if count:
            files_with_unsafe[relative_path] = count

    unexpected = sorted(set(files_with_unsafe) - ALLOWED_FILES)
    if unexpected:
        print("unreviewed Rust unsafe tokens found in:", file=sys.stderr)
        for path in unexpected:
            print(f"  {path} ({files_with_unsafe[path]})", file=sys.stderr)
        return 1

    total = sum(files_with_unsafe.values())
    if total > MAX_UNSAFE_TOKENS:
        print(
            f"unsafe token count {total} exceeds reviewed limit {MAX_UNSAFE_TOKENS}",
            file=sys.stderr,
        )
        return 1

    print(
        f"Rust unsafe audit passed: {total} token(s) in {len(files_with_unsafe)} reviewed file(s) "
        f"(limit {MAX_UNSAFE_TOKENS})"
    )
    return 0


def main() -> int:
    try:
        _self_test()
    except AssertionError as error:
        print(error, file=sys.stderr)
        return 1
    repo_root = Path(__file__).resolve().parents[1]
    root_args = sys.argv[1:] or AUDIT_ROOTS
    roots = [
        (Path(root) if Path(root).is_absolute() else repo_root / root).resolve()
        for root in root_args
    ]
    for root in roots:
        if not root.is_dir():
            print(f"Rust source directory does not exist: {root}", file=sys.stderr)
            return 2
    return audit(roots)


if __name__ == "__main__":
    raise SystemExit(main())
