#!/usr/bin/env python3
"""Guard the zune-jpeg pin that keeps decoded preview pixels stable.

The parity rehearsal compares decoded RGB output between a fixed baseline and
the branch. zune-jpeg 0.5.17 rewrote the YCbCr to RGB conversion: encoded JPEG
bytes stay identical while decoded pixels differ for some content (measured on
gradient and noise images), which fails the corpus PDF thumbnail. The hold is
lock-only because zune-jpeg is transitive through image, so this check is what
stops a routine `cargo update` from lifting it. Revisit it together with a
parity baseline refresh.
"""

from pathlib import Path
import re
import unittest

root = Path(__file__).resolve().parents[1]
version = "0.5.15"
checksum = "27bc9d5b815bc103f142aa054f561d9187d191692ec7c2d1e2b4737f8dbd7296"


def package_block(text):
    match = re.search(
        r'\[\[package\]\]\nname = "zune-jpeg"\n(.*?)(?=\n\[\[package\]\]|\Z)',
        text,
        re.S,
    )
    return match.group(1) if match else ""


class ZuneJpegDependency(unittest.TestCase):
    def test_workspace_lock_uses_pinned_version(self):
        block = package_block((root / "Cargo.lock").read_text(encoding="utf-8"))
        self.assertIn(f'version = "{version}"', block)
        self.assertIn(f'checksum = "{checksum}"', block)
        self.assertNotIn('version = "0.5.17"', block)

    def test_guard_runs_in_ci(self):
        ci = (root / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        self.assertIn("run: python3 scripts/test-zune-jpeg-dependency.py", ci)


if __name__ == "__main__":
    unittest.main()
