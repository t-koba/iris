#!/usr/bin/env python3
"""Regression guard for Iris dependency compatibility patches.

Iris no longer carries a modified `vendor/block` copy or a git-pinned third
party fork. metal-rs 0.32 and wgpu-hal 27 still need the block 0.1.6 API, so
Iris owns a small ABI facade at `crates/block-compat` built over released
block2 0.6.2 runtime symbols. This check binds both manifests and locks to
that local patch and verifies that the detached `crates/ui-shell/fuzz`
workspace uses the same three patches (block, lru and paste) with
matching locked sources. Detached fuzz workspaces that declare
`[patch.crates-io]` are also compared against the root manifest's canonical
patch sources, so a patch cannot be silently relocated to a different source
in only one graph.
"""

from pathlib import Path
import tomllib
import unittest

root = Path(__file__).resolve().parents[1]
fuzz_manifest = "crates/ui-shell/fuzz/Cargo.toml"
fuzz_lock = "crates/ui-shell/fuzz/Cargo.lock"
fork_url = "https://github.com/vaimeai/rust-block"
fork_rev = "b88ec0f"
fork_commit = "b88ec0fad1ed2a675bef651e8e23d49b649ba0be"
registry_source = "registry+https://github.com/rust-lang/crates.io-index"
block2_checksum = "cdeb9d870516001442e364c5220d3574d2da8dc765554b4a617230d33fa58ef5"
cryoglyph_checksum = "08bc795bdbccdbd461736fb163930a009da6597b226d6f6fce33e7a8eb6ec519"
lru_checksum = "ef9ac18847474e638e3702b76c65d4eb93428471a74778ef0f1be711717f89b5"


def read(relative):
    return (root / relative).read_text(encoding="utf-8")


def manifest_files():
    return [root / "Cargo.toml", *(root / "crates").glob("*/Cargo.toml")]


def lockfile_bytes():
    return {
        path.relative_to(root).as_posix(): path.read_bytes()
        for path in sorted(root.rglob("Cargo.lock"))
        if "target" not in path.parts
    }


def canonical_source(entry, manifest):
    """Identify a patch source independently of how the manifest spells it."""
    if "path" in entry:
        return ("path", str((manifest.parent / entry["path"]).resolve()))
    if "git" in entry:
        selectors = tuple(
            sorted((key, entry[key]) for key in ("rev", "branch", "tag") if key in entry)
        )
        return ("git", entry["git"], selectors)
    return ("other", tuple(sorted((key, repr(value)) for key, value in entry.items())))


def patch_sources(text, relative):
    patches = tomllib.loads(text).get("patch", {}).get("crates-io", {})
    manifest = root / relative
    return {name: canonical_source(entry, manifest) for name, entry in patches.items()}


def detached_patch_manifests():
    """Fuzz workspace manifests that actually declare a crates-io patch table."""
    manifests = {}
    for path in sorted((root / "crates").glob("*/fuzz/Cargo.toml")):
        text = path.read_text(encoding="utf-8")
        if "crates-io" in tomllib.loads(text).get("patch", {}):
            manifests[path.relative_to(root).as_posix()] = text
    return manifests


def patch_source_mismatches(root_text, detached_texts):
    root_sources = patch_sources(root_text, "Cargo.toml")
    mismatches = []
    for relative, text in detached_texts.items():
        for name, source in patch_sources(text, relative).items():
            if name not in root_sources:
                continue
            expected = root_sources[name]
            if source != expected:
                mismatches.append(
                    f"{relative}: patch {name} resolves to {source}, root resolves to {expected}"
                )
    return mismatches


class BlockDependency(unittest.TestCase):
    def test_in_repo_copy_is_removed(self):
        self.assertFalse((root / "vendor/block").exists(), "modified vendor/block copy is still present")
        for relative in ("Cargo.toml", "docs/architecture.md", ".gitattributes", ".github/workflows/ci.yml"):
            self.assertNotIn("vendor/block", read(relative), f"{relative} still names vendor/block")

    def test_no_git_fork_in_manifests_or_locks(self):
        for manifest in manifest_files():
            with self.subTest(manifest=manifest.relative_to(root).as_posix()):
                text = manifest.read_text(encoding="utf-8")
                for marker in (fork_url, fork_rev, fork_commit):
                    self.assertNotIn(marker, text, f"{marker} remains in {manifest.name}")
        for relative, data in lockfile_bytes().items():
            with self.subTest(lock=relative):
                text = data.decode("utf-8")
                for marker in (fork_url, fork_rev, fork_commit):
                    self.assertNotIn(marker, text, f"{marker} remains in {relative}")

    def test_manifests_use_the_local_facade(self):
        workspace = tomllib.loads(read("Cargo.toml"))
        self.assertIn("crates/block-compat", workspace["workspace"]["members"])
        root_entry = workspace["patch"]["crates-io"]["block"]
        self.assertEqual(root_entry, {"path": "crates/block-compat"})

        fuzz = tomllib.loads(read(fuzz_manifest))
        self.assertEqual(
            fuzz["patch"]["crates-io"]["block"],
            {"path": "../../../crates/block-compat"},
        )
        self.assertEqual((root / "crates/block-compat").resolve(),
                         (root / "crates/ui-shell/fuzz" / "../../../crates/block-compat").resolve())
        self.assertTrue((root / "crates/block-compat/src/lib.rs").is_file())

    def test_locks_resolve_local_block_with_registry_block2(self):
        for lock in ("Cargo.lock", fuzz_lock):
            with self.subTest(lock=lock):
                packages = tomllib.loads(read(lock))["package"]
                matches = [package for package in packages if package.get("name") == "block"]
                self.assertEqual(len(matches), 1, "expected one locked block package")
                block = matches[0]
                self.assertEqual(block["version"], "0.1.6")
                self.assertNotIn("source", block, "block must resolve from the local patch")
                self.assertNotIn("checksum", block)
                # The test-only union crate is merged into the facade's lock entry.
                dependencies = [
                    dependency for dependency in block["dependencies"]
                    if dependency != "iris-test-support"
                ]
                self.assertEqual(dependencies, ["block2 0.6.2"])

                matches = [
                    package for package in packages
                    if package.get("name") == "block2" and package.get("version") == "0.6.2"
                ]
                self.assertEqual(len(matches), 1, "expected one locked block2 0.6.2 package")
                block2 = matches[0]
                self.assertEqual(block2["source"], registry_source)
                self.assertEqual(block2["checksum"], block2_checksum)

                for dependent, version in (("metal", "0.32.0"), ("wgpu-hal", "27.0.4")):
                    matches = [
                        package for package in packages
                        if package.get("name") == dependent and package.get("version") == version
                    ]
                    self.assertEqual(len(matches), 1, f"expected one locked {dependent}")
                    self.assertIn("block", matches[0]["dependencies"])

    def test_guard_runs_in_ci(self):
        self.assertIn("python3 scripts/test-block-dependency.py", read(".github/workflows/ci.yml"))


class FuzzCompatibilityPatches(unittest.TestCase):
    """The detached fuzz workspace must not silently drop a root compatibility patch."""

    def locked(self, packages, name, version=None):
        matches = [
            package for package in packages
            if package.get("name") == name and (version is None or package.get("version") == version)
        ]
        self.assertEqual(len(matches), 1, f"expected one locked {name} {version or ''} package")
        return matches[0]

    def test_manifest_has_required_patches(self):
        patches = tomllib.loads(read(fuzz_manifest))["patch"]["crates-io"]
        self.assertEqual(
            patches,
            {
                "block": {"path": "../../../crates/block-compat"},
                "dispatch": {"path": "../../../crates/dispatch-compat"},
                "lru": {"path": "../../../crates/lru-compat"},
                "paste": {"path": "../../../crates/paste-compat"},
            },
        )
        for relative, text in detached_patch_manifests().items():
            self.assertNotIn("jpegxr", patch_sources(text, relative),
                             f"{relative} still patches jpegxr")
        self.assertNotIn("jpegxr", patch_sources(read("Cargo.toml"), "Cargo.toml"))

    def test_lock_resolves_patched_sources(self):
        packages = tomllib.loads(read(fuzz_lock))["package"]
        block = self.locked(packages, "block")
        self.assertEqual(block["version"], "0.1.6")
        self.assertNotIn("source", block, "local block facade is not used in the fuzz graph")
        self.assertNotIn("checksum", block)
        # The test-only union crate is merged into the facade's lock entry.
        dependencies = [
            dependency for dependency in block["dependencies"]
            if dependency != "iris-test-support"
        ]
        self.assertEqual(dependencies, ["block2 0.6.2"])

        paste = self.locked(packages, "paste", "1.0.15")
        self.assertNotIn("source", paste, "paste no longer resolves from the local patch")
        self.assertNotIn("checksum", paste)

        cryoglyph = self.locked(packages, "cryoglyph", "0.1.0")
        self.assertEqual(cryoglyph["source"], registry_source)
        self.assertEqual(cryoglyph["checksum"], cryoglyph_checksum)
        self.assertIn("lru 0.16.4", cryoglyph["dependencies"])

        facade = self.locked(packages, "lru", "0.16.4")
        self.assertNotIn("source", facade, "lru facade must resolve from the local patch")
        self.assertNotIn("checksum", facade)
        self.assertEqual(facade["dependencies"], ["lru 0.18.5"])
        fixed = self.locked(packages, "lru", "0.18.5")
        self.assertEqual(fixed["source"], registry_source)
        self.assertEqual(fixed["checksum"], lru_checksum)


class DetachedPatchSources(unittest.TestCase):
    """Detached fuzz graphs must patch the same source as the product graph."""

    def test_detached_patches_match_root_sources(self):
        self.assertEqual(
            patch_source_mismatches(read("Cargo.toml"), detached_patch_manifests()), [],
        )

    def test_root_only_block_relocation_is_detected(self):
        detached = detached_patch_manifests()
        root_text = read("Cargo.toml")
        locks_before = lockfile_bytes()
        self.assertEqual(
            patch_source_mismatches(root_text, detached), [], "current sources must agree",
        )

        relocated = root_text.replace(
            'block = { path = "crates/block-compat" }',
            'block = { path = "crates/lru-compat" }',
        )
        self.assertNotEqual(root_text, relocated, "root block patch literal not found")
        self.assertTrue((root / "crates/lru-compat").is_dir(), "replacement directory must exist")

        failures = patch_source_mismatches(relocated, detached)
        expected_manifests = sorted(
            relative
            for relative, text in detached.items()
            if "block" in patch_sources(text, relative)
        )
        self.assertTrue(expected_manifests, "no detached manifest declares a block patch")
        self.assertEqual(
            sorted(failure.split(":", 1)[0] for failure in failures), expected_manifests,
        )
        self.assertTrue(all("patch block " in failure for failure in failures))

        # The relocation is comparison input only: no manifest or lockfile was written.
        self.assertEqual(detached, detached_patch_manifests())
        self.assertEqual(root_text, read("Cargo.toml"))
        self.assertEqual(locks_before, lockfile_bytes())


if __name__ == "__main__":
    unittest.main()
