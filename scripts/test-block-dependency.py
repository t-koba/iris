#!/usr/bin/env python3
"""Regression guard for Iris dependency compatibility patches.

Iris no longer carries a modified `vendor/block` copy. metal-rs still needs
block 0.1.6, whose upstream release declares an uninhabited FFI marker; a
public MIT-licensed fork keeps the same API/ABI with an inhabited marker and
is pinned by commit. This check binds the root manifest and lock to that seam
and verifies that the detached `crates/ui-shell/fuzz` workspace uses the same
four patches (block, cryoglyph, jpegxr and paste) with matching locked sources.
"""

from pathlib import Path
import re
import tomllib
import unittest

root = Path(__file__).resolve().parents[1]
fuzz_manifest = "crates/ui-shell/fuzz/Cargo.toml"
fuzz_lock = "crates/ui-shell/fuzz/Cargo.lock"
fork_url = "https://github.com/vaimeai/rust-block"
fork_rev = "b88ec0f"
fork_commit = "b88ec0fad1ed2a675bef651e8e23d49b649ba0be"


def read(relative):
    return (root / relative).read_text(encoding="utf-8")


class BlockDependency(unittest.TestCase):
    def test_in_repo_copy_is_removed(self):
        self.assertFalse((root / "vendor/block").exists(), "modified vendor/block copy is still present")
        for relative in ("Cargo.toml", "docs/architecture.md", ".gitattributes", ".github/workflows/ci.yml"):
            self.assertNotIn("vendor/block", read(relative), f"{relative} still names vendor/block")

    def test_manifest_uses_pinned_public_fork(self):
        patch = re.search(r"\[patch\.crates-io\]\n(.*?)(?=\n\[|\Z)", read("Cargo.toml"), re.S).group(1)
        entry = next(line for line in patch.splitlines() if line.startswith("block = "))
        self.assertIn(f'git = "{fork_url}"', entry)
        self.assertIn(f'rev = "{fork_rev}"', entry)
        self.assertNotIn("path =", entry)
        self.assertIn("MIT", patch)

    def test_lock_pins_the_fork_commit(self):
        lock = read("Cargo.lock")
        package = re.search(r'\[\[package\]\]\nname = "block"\n(.*?)(?=\n\[\[package\]\]|\Z)', lock, re.S).group(1)
        self.assertIn(f"git+{fork_url}?rev={fork_rev}#{fork_commit}", package)

    def test_guard_runs_in_ci(self):
        self.assertIn("python3 scripts/test-block-dependency.py", read(".github/workflows/ci.yml"))


class FuzzCompatibilityPatches(unittest.TestCase):
    """The detached fuzz workspace must not silently drop a root compatibility patch."""

    def locked(self, packages, name):
        matches = [package for package in packages if package.get("name") == name]
        self.assertEqual(len(matches), 1, f"expected one locked {name} package")
        return matches[0]

    def test_manifest_has_all_four_patches(self):
        patches = tomllib.loads(read(fuzz_manifest))["patch"]["crates-io"]
        self.assertEqual(
            patches,
            {
                "block": {"git": fork_url, "rev": fork_rev},
                "cryoglyph": {"path": "../../../vendor/cryoglyph"},
                "jpegxr": {"path": "../../../vendor/jpegxr"},
                "paste": {"path": "../../../crates/paste-compat"},
            },
        )

    def test_lock_resolves_patched_sources(self):
        packages = tomllib.loads(read(fuzz_lock))["package"]
        block = self.locked(packages, "block")
        self.assertEqual(block["version"], "0.1.6")
        self.assertEqual(block["source"], f"git+{fork_url}?rev={fork_rev}#{fork_commit}")
        self.assertNotIn("checksum", block)

        for name, version in (("cryoglyph", "0.1.0"), ("jpegxr", "0.3.1"), ("paste", "1.0.15")):
            package = self.locked(packages, name)
            self.assertEqual(package["version"], version)
            self.assertNotIn("source", package, f"{name} no longer resolves from the local patch")
            self.assertNotIn("checksum", package)


if __name__ == "__main__":
    unittest.main()
