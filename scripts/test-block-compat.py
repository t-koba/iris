#!/usr/bin/env python3
"""Regression guard for the Iris-owned `block` compatibility facade.

metal 0.32 and wgpu-hal 27 still require the block 0.1.6 API. Iris no longer
pins a third-party git fork: `crates/block-compat` implements the Apple Blocks
ABI itself and uses released block2 0.6.2 only for its runtime FFI symbols.
This checks that the facade carries no copied source, that both manifests
patch to it, that no lockfile resolves the old git source, and that CI runs
this guard. The Rust build checks that the ABI glue compiles.
"""

from pathlib import Path
import re
import tomllib
import unittest

root = Path(__file__).resolve().parents[1]
facade = root / "crates/block-compat"
registry_source = "registry+https://github.com/rust-lang/crates.io-index"
fork_url = "https://github.com/vaimeai/rust-block"
fork_rev = "b88ec0f"
fork_commit = "b88ec0fad1ed2a675bef651e8e23d49b649ba0be"


def read(relative):
    return (root / relative).read_text(encoding="utf-8")


def lockfiles():
    return sorted(
        path for path in root.rglob("Cargo.lock")
        if "target" not in path.parts
    )


class BlockFacade(unittest.TestCase):
    def test_facade_contains_only_manifest_and_source(self):
        files = {str(path.relative_to(facade)) for path in facade.rglob("*") if path.is_file()}
        self.assertEqual(files, {"Cargo.toml", "src/lib.rs"},
                         "facade contains copied third-party files")

    def test_manifest_declares_iris_owned_facade_with_released_block2(self):
        manifest = tomllib.loads(read("crates/block-compat/Cargo.toml"))
        package = manifest["package"]
        self.assertEqual(package["name"], "block")
        self.assertEqual(package["version"], "0.1.6")
        self.assertEqual(package["edition"], "2021")
        self.assertFalse(package["publish"])
        self.assertNotIn("git", str(manifest))
        self.assertNotIn(fork_url, str(manifest))
        target = manifest["target"]['cfg(target_vendor = "apple")']
        dependency = target["dependencies"]["block2"]
        self.assertEqual(dependency if isinstance(dependency, str) else dependency["version"],
                         "=0.6.2")
        self.assertNotIn("dependencies", manifest, "block2 must stay Apple-only")

    def test_glue_defines_the_required_api_without_third_party_source(self):
        source = read("crates/block-compat/src/lib.rs")
        # Ownership/copy/dispose behavior is covered by the macOS-only Rust
        # test final_release_drops_captured_closure_once, not by spelling.
        for marker in (
            "Iris-owned", "No third-party `block` implementation is copied here",
            "pub trait BlockArguments", "unsafe fn call_block<R>",
            "pub struct Block<A, R>",
            "pub struct RcBlock<A, R>", "pub unsafe fn new(ptr:",
            "impl<A, R> Deref for RcBlock<A, R>",
            "pub trait IntoConcreteBlock<A>", "type Ret",
            "fn into_concrete_block(self)", "pub struct ConcreteBlock<A, R, F>",
            "impl<A, R, F> Clone for ConcreteBlock<A, R, F>",
            "impl<A, R, F> Deref for ConcreteBlock<A, R, F>",
            "impl<A, R, F> DerefMut for ConcreteBlock<A, R, F>",
        ):
            self.assertIn(marker, source, f"{marker} is missing from the facade")
        self.assertEqual(source.count("impl_block_arguments!("), 13,
                         "BlockArguments must cover tuple arities 0..=12")
        self.assertEqual(source.count("impl_into_concrete_block!("), 13,
                         "IntoConcreteBlock must cover tuple arities 0..=12")
        self.assertEqual(
            set(re.findall(r"runtime::(\w+)", source)),
            {"_NSConcreteStackBlock", "_Block_copy", "_Block_release"},
            "block2 must supply only the runtime FFI symbols",
        )
        self.assertNotIn("block2::Block", source)
        self.assertNotIn("block2::ConcreteBlock", source)
        self.assertNotIn("block2::IntoBlock", source)

    def test_both_manifests_patch_to_the_facade(self):
        workspace = tomllib.loads(read("Cargo.toml"))
        self.assertIn("crates/block-compat", workspace["workspace"]["members"])
        self.assertEqual(workspace["patch"]["crates-io"]["block"],
                         {"path": "crates/block-compat"})
        fuzz = tomllib.loads(read("crates/ui-shell/fuzz/Cargo.toml"))
        self.assertEqual(fuzz["patch"]["crates-io"]["block"],
                         {"path": "../../../crates/block-compat"})
        self.assertEqual((root / "crates/ui-shell/fuzz" / "../../../crates/block-compat").resolve(),
                         facade.resolve())

    def test_locks_resolve_the_local_facade_without_a_git_source(self):
        self.assertIn("Cargo.lock", {path.relative_to(root).as_posix() for path in lockfiles()})
        self.assertIn("crates/ui-shell/fuzz/Cargo.lock",
                      {path.relative_to(root).as_posix() for path in lockfiles()})
        for lock in lockfiles():
            text = lock.read_text(encoding="utf-8")
            with self.subTest(lock=lock.relative_to(root).as_posix()):
                for marker in (fork_url, fork_rev, fork_commit):
                    self.assertNotIn(marker, text, f"{marker} remains in {lock.name}")
                packages = tomllib.loads(text)["package"]
                blocks = [package for package in packages if package.get("name") == "block"]
                if not blocks:
                    continue
                self.assertEqual(len(blocks), 1)
                self.assertNotIn("source", blocks[0])
                # The test-only union crate is merged into the facade's lock entry.
                dependencies = [
                    dependency for dependency in blocks[0]["dependencies"]
                    if dependency != "iris-test-support"
                ]
                self.assertEqual(dependencies, ["block2 0.6.2"])
                block2 = [
                    package for package in packages
                    if package.get("name") == "block2" and package.get("version") == "0.6.2"
                ]
                self.assertEqual(len(block2), 1)
                self.assertEqual(block2[0]["source"], registry_source)

    def test_guard_runs_in_ci(self):
        self.assertIn("python3 scripts/test-block-compat.py", read(".github/workflows/ci.yml"))


if __name__ == "__main__":
    unittest.main()
