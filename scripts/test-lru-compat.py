#!/usr/bin/env python3
"""Regression guard for the Iris-owned `lru` compatibility facade.

Unmodified cryoglyph 0.1.0 requires lru 0.16, whose `pop_lru` has a
use-after-free. Iris patches lru to a facade version 0.16.4 that re-exports
fixed lru 0.18.5, so cryoglyph stays on crates.io and no third-party text
rendering source is vendored. This is configuration evidence; the Rust build
checks that the facade compiles and renders text.
"""

from pathlib import Path
import tomllib
import unittest

root = Path(__file__).resolve().parents[1]
registry_source = "registry+https://github.com/rust-lang/crates.io-index"
cryoglyph_checksum = "08bc795bdbccdbd461736fb163930a009da6597b226d6f6fce33e7a8eb6ec519"
lru_checksum = "ef9ac18847474e638e3702b76c65d4eb93428471a74778ef0f1be711717f89b5"
facade = root / "crates/lru-compat"


def read(relative):
    return (root / relative).read_text(encoding="utf-8")


def locked(packages, name, version):
    matches = [
        package for package in packages
        if package.get("name") == name and package.get("version") == version
    ]
    if len(matches) != 1:
        raise AssertionError(f"expected one locked {name} {version} package, got {len(matches)}")
    return matches[0]


class LruFacade(unittest.TestCase):
    def test_vendor_copy_is_removed(self):
        self.assertFalse((root / "vendor/cryoglyph").exists(),
                         "modified vendor/cryoglyph copy is still present")
        for relative in ("Cargo.toml", "crates/ui-shell/fuzz/Cargo.toml"):
            self.assertNotIn("vendor/cryoglyph", read(relative),
                             f"{relative} still patches vendor/cryoglyph")

    def test_facade_contains_no_third_party_source(self):
        files = {str(path.relative_to(facade)) for path in facade.rglob("*") if path.is_file()}
        self.assertEqual(files, {"Cargo.toml", "src/lib.rs"},
                         "facade contains copied third-party files")
        manifest = tomllib.loads(read("crates/lru-compat/Cargo.toml"))["package"]
        self.assertEqual(manifest["name"], "lru")
        self.assertEqual(manifest["version"], "0.16.4")
        self.assertEqual(manifest["edition"], "2021")
        self.assertFalse(manifest["publish"])
        dependency = tomllib.loads(read("crates/lru-compat/Cargo.toml"))["dependencies"]["lru_fixed"]
        self.assertEqual(dependency, {
            "package": "lru", "version": "=0.18.5", "default-features": False,
        })
        source = read("crates/lru-compat/src/lib.rs")
        code = [
            line for line in source.splitlines()
            if line.strip() and not line.lstrip().startswith("//!")
        ]
        self.assertEqual(code, ["pub use lru_fixed::*;"],
                         "facade contains code beyond the re-export")

    def test_both_manifests_patch_lru_to_the_facade(self):
        workspace = tomllib.loads(read("Cargo.toml"))
        self.assertIn("crates/lru-compat", workspace["workspace"]["members"])
        root_patches = workspace["patch"]["crates-io"]
        self.assertEqual(root_patches["lru"], {"path": "crates/lru-compat"})
        self.assertNotIn("cryoglyph", root_patches)
        self.assertEqual((root / "crates/lru-compat").resolve(), facade.resolve())

        fuzz_patches = tomllib.loads(read("crates/ui-shell/fuzz/Cargo.toml"))["patch"]["crates-io"]
        self.assertEqual(fuzz_patches["lru"], {"path": "../../../crates/lru-compat"})
        self.assertNotIn("cryoglyph", fuzz_patches)
        self.assertEqual(
            (root / "crates/ui-shell/fuzz" / "../../../crates/lru-compat").resolve(),
            facade.resolve(),
        )

    def test_lockfiles_use_local_facade_and_registry_cryoglyph(self):
        for lock in ("Cargo.lock", "crates/ui-shell/fuzz/Cargo.lock"):
            with self.subTest(lock=lock):
                packages = tomllib.loads(read(lock))["package"]
                cryoglyph = locked(packages, "cryoglyph", "0.1.0")
                self.assertEqual(cryoglyph["source"], registry_source)
                self.assertEqual(cryoglyph["checksum"], cryoglyph_checksum)
                self.assertIn("lru 0.16.4", cryoglyph["dependencies"])

                facade_package = locked(packages, "lru", "0.16.4")
                self.assertNotIn("source", facade_package, "lru facade is not local")
                self.assertNotIn("checksum", facade_package)
                self.assertEqual(facade_package["dependencies"], ["lru 0.18.5"])

                fixed = locked(packages, "lru", "0.18.5")
                self.assertEqual(fixed["source"], registry_source)
                self.assertEqual(fixed["checksum"], lru_checksum)

    def test_guard_runs_in_ci(self):
        self.assertIn("python3 scripts/test-lru-compat.py", read(".github/workflows/ci.yml"))


if __name__ == "__main__":
    unittest.main()
