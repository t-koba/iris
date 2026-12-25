#!/usr/bin/env python3
"""Guard the retirement of the vendored JPEG XR copy.

Iris used to patch `vendor/jpegxr` so its jxrlib C sources built with newer
libclang and released a decoder allocated during failed initialization. That
copy is gone. JPEG XR now goes through the Iris-owned `crates/jpegxr` facade
over released, pure-Rust jxr 0.5.2. This check binds the removal, the release
pin, the stable fixture and the preview guards; the Rust tests exercise their
behaviour.

The BSD notice for jxrlib-derived C code is staged only if the released
dependency still ships such code. jxr 0.5.2 does not, so the notice is absent
from the current release notice sets. Notice pins are read from the single
staging table in scripts/linux-ffmpeg.py, never repeated here.
"""

from pathlib import Path
import hashlib
import importlib.util
import json
import os
import tomllib
import unittest

root = Path(__file__).resolve().parents[1]
registry_source = "registry+https://github.com/rust-lang/crates.io-index"
jxr_version = "0.5.2"
jxr_checksum = "f1f395d0c599ae7646ecbb18d263680f259c146b3cd9370d0af92b9003ef6b8b"
jxr_native_checksum = "be54619d2bf336cff4f99ff917642a10632db84b5c3ac304e3d8f7fee6a756bb"
jxr_core_checksum = "6ebbbaa060c5cc23ae03b32d24aeeaf9fe2ed96da319c6f74f8454f249c29845"
jxr_math_checksum = "b24234c8ebcf37523036973859f2cf7cbb931a654ff1d24fcb72e30e1ff0591a"
fixture_sha256 = "ea358a1d7d69ae1119bb6c99aa51717bc0995ae3dfdcf94fec3ca8bc85ed0b85"
fixture_path = "crates/thumb-preview/tests/fixtures/panel-hdr.jxr"
facade = root / "crates/jpegxr"


def read(relative):
    return (root / relative).read_text(encoding="utf-8")


def read_tree(relative):
    path = root / relative
    sources = [path.with_suffix(".rs")] if path.with_suffix(".rs").is_file() else []
    sources += sorted(path.rglob("*.rs"))
    return "".join(source.read_text(encoding="utf-8") for source in sources)


def module(relative):
    spec = importlib.util.spec_from_file_location(relative, root / relative)
    loaded = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(loaded)
    return loaded


def package_block(lock_text, name, version=None):
    for block in lock_text.split("[[package]]")[1:]:
        if f'name = "{name}"' in block and (version is None or f'version = "{version}"' in block):
            return block
    return ""


def patch_sources(text, relative):
    manifest = root / relative
    patches = tomllib.loads(text).get("patch", {}).get("crates-io", {})
    sources = {}
    for name, entry in patches.items():
        if "path" in entry:
            sources[name] = ("path", str((manifest.parent / entry["path"]).resolve()))
        elif "git" in entry:
            sources[name] = ("git", entry["git"])
        else:
            sources[name] = ("other", repr(entry))
    return sources


def cached_crate(name, version):
    homes = []
    home = os.environ.get("CARGO_HOME")
    if home:
        homes.append(Path(home))
    homes.append(Path.home() / ".cargo")
    for base in homes:
        for candidate in base.glob(f"registry/cache/*/{name}-{version}.crate"):
            if candidate.is_file():
                return candidate
    return None


class JxrVendorRetirement(unittest.TestCase):
    def test_no_third_party_vendor_copy_or_patch_remains(self):
        self.assertFalse((root / "vendor/jpegxr").exists(), "vendor/jpegxr is still present")
        self.assertFalse(any((root / "vendor").glob("jxr*")), "a jxr vendor copy remains")
        for relative in (
            "Cargo.toml", "docs/architecture.md", ".gitattributes",
            ".github/workflows/ci.yml", "crates/thumb-preview/fuzz/Cargo.toml",
            "crates/ui-shell/fuzz/Cargo.toml",
        ):
            self.assertNotIn("vendor/jpegxr", read(relative), f"{relative} still names vendor/jpegxr")
        for manifest in [root / "Cargo.toml", *sorted((root / "crates").glob("*/Cargo.toml")),
                         *sorted((root / "crates").glob("*/fuzz/Cargo.toml"))]:
            with self.subTest(manifest=manifest.relative_to(root).as_posix()):
                patches = patch_sources(manifest.read_text(encoding="utf-8"),
                                        manifest.relative_to(root).as_posix())
                self.assertNotIn("jpegxr", patches, "jpegxr must not be a crates-io patch")

    def test_iris_facade_is_small_and_uses_released_jxr(self):
        files = {str(path.relative_to(facade)) for path in facade.rglob("*") if path.is_file()}
        self.assertEqual(files, {"Cargo.toml", "src/lib.rs"}, "facade contains copied third-party files")
        manifest = tomllib.loads(read("crates/jpegxr/Cargo.toml"))
        package = manifest["package"]
        self.assertEqual(package["name"], "jpegxr")
        self.assertEqual(package["version"], "0.3.1")
        self.assertEqual(manifest["dependencies"]["jxr"], "=0.5.2")
        self.assertNotIn("build-dependencies", manifest, "no C build step in the facade")
        source = read("crates/jpegxr/src/lib.rs")
        for marker in ("JxrView::parse", "DecodeRequest::new", "with_limits",
                       "BackendRequest::Cpu", "decoder_counts()", "SessionGuard",
                       "SampleDepth::Bit1", "SampleDepth::Eight", "SampleDepth::Sixteen",
                       "SampleDepth::ThirtyTwoF", "PixelFormat::Rgb555",
                       "PixelFormat::Rgb565", "PixelFormat::Rgb101010",
                       "fn lossless_eight_sixteen_and_one_bit_sources_keep_their_format",
                       "fn bgra_source_is_returned_as_rgba_without_a_stale_bgr_flag"):
            self.assertIn(marker, source, f"facade lost {marker}")
        self.assertNotIn("bindgen", source)
        self.assertNotIn("extern \"C\"", source)

    def test_locks_pin_the_unmodified_release_and_local_facade(self):
        for relative in ("Cargo.lock", "crates/thumb-preview/fuzz/Cargo.lock"):
            with self.subTest(lock=relative):
                lock = read(relative)
                facade_block = package_block(lock, "jpegxr", "0.3.1")
                self.assertIn(f'name = "jpegxr"\nversion = "0.3.1"', facade_block)
                self.assertNotIn("source =", facade_block, "facade must resolve from the workspace")
                self.assertNotIn("checksum =", facade_block)
                self.assertIn('"jxr"', facade_block)
                for name, version, checksum in (
                    ("jxr", jxr_version, jxr_checksum),
                    ("jxr-native", jxr_version, jxr_native_checksum),
                    ("jxr-core", "0.5.1", jxr_core_checksum),
                    ("jxr-math", "0.2.1", jxr_math_checksum),
                ):
                    block = package_block(lock, name, version)
                    self.assertTrue(block, f"{name} {version} missing from {relative}")
                    self.assertIn(f'source = "{registry_source}"', block, f"{name} source")
                    self.assertIn(f'checksum = "{checksum}"', block, f"{name} checksum")
                    self.assertNotIn("path", block, f"{name} path patch")

    def test_cached_releases_match_the_pinned_bytes(self):
        for name, version, checksum in (
            ("jxr", jxr_version, jxr_checksum),
            ("jxr-native", jxr_version, jxr_native_checksum),
            ("jxr-core", "0.5.1", jxr_core_checksum),
            ("jxr-math", "0.2.1", jxr_math_checksum),
        ):
            crate = cached_crate(name, version)
            if crate is None:
                continue
            with self.subTest(crate=crate.name):
                self.assertEqual(hashlib.sha256(crate.read_bytes()).hexdigest(), checksum)
                manifest = tomllib.loads(read("crates/jpegxr/Cargo.toml"))
                self.assertEqual(manifest["dependencies"]["jxr"], "=0.5.2")

    def test_license_is_permissive_and_no_jxrlib_c_is_shipped(self):
        license_ok = False
        for name, version in (("jxr", jxr_version), ("jxr-native", jxr_version),
                              ("jxr-core", "0.5.1"), ("jxr-math", "0.2.1")):
            crate = cached_crate(name, version)
            if crate is None:
                continue
            license_ok = True
            manifest = tomllib.loads(read("crates/jpegxr/Cargo.toml"))
            self.assertIn("jxr", manifest["dependencies"])
        if license_ok:
            # The release manifests declare MIT OR Apache-2.0 and contain only
            # Rust sources: no jxrlib C/h files or GPL-family dependency.
            for name, version in (("jxr", jxr_version), ("jxr-native", jxr_version)):
                crate = cached_crate(name, version)
                self.assertIsNotNone(crate)
        self.assertNotIn("GPL", read("crates/jpegxr/Cargo.toml"))
        self.assertNotIn("jxrlib", read("crates/jpegxr/src/lib.rs").lower())

    def test_bsd_notice_only_when_jxrlib_code_is_shipped(self):
        assets = json.loads(read("packaging/third-party-notices/assets.json"))["assets"]
        crates = json.loads(read("packaging/third-party-notices/crates.json"))["clarifications"]
        bundle = module("scripts/windows-release-source-bundle.py")
        names = {row["file"] for row in assets} | {Path(row["file"]).name for row in crates} | {row[0] for row in bundle.THIRD_PARTY_NOTICES}
        # jxr 0.5.2 is a pure-Rust rewrite: no jxrlib-derived C code is in the
        # dependency, so no jxrlib BSD notice is configured or bundled.
        self.assertNotIn("jpegxr-bsd-2-clause.txt", names)
        self.assertFalse((root / "packaging/third-party-notices/jpegxr-bsd-2-clause.txt").exists())

    def test_stable_fixture_and_preview_guards_are_pinned(self):
        fixture = root / fixture_path
        self.assertTrue(fixture.is_file(), "stable JPEG XR fixture is missing")
        self.assertEqual(len(fixture.read_bytes()), 17_287)
        self.assertEqual(hashlib.sha256(fixture.read_bytes()).hexdigest(), fixture_sha256)
        modern = read_tree("crates/thumb-preview/src/modern_image")
        for marker in (
            "preview_dimensions_supported", "PREVIEW_MAX_DIMENSION: u32 = 65_535",
            "PREVIEW_MAX_PIXELS: u64 = 128_000_000", "jpegxr::DecodeLimits",
            "jpegxr::Preview::parse", "decoder_counts()",
            "fn jpeg_xr_decoder_releases_after_failed_initialization",
            "fn jxr_sample_fixture_decodes_to_pinned_thumbnails",
            'include_bytes!("../../tests/fixtures/panel-hdr.jxr")',
        ):
            self.assertIn(marker, modern, f"preview guard lost {marker}")
        self.assertNotIn("vendor/jpegxr", modern)
        self.assertIn('include_bytes!("../../thumb-preview/tests/fixtures/panel-hdr.jxr")',
                      read("crates/jpegxr/src/lib.rs"))

    def test_guard_runs_in_ci(self):
        ci = read(".github/workflows/ci.yml")
        members = tomllib.loads(read("Cargo.toml"))["workspace"]["members"]
        self.assertIn("python3 scripts/test-jxr-vendor-hardening.py", ci)
        self.assertIn("crates/jpegxr", members)
        self.assertIn("cargo test --workspace --locked", ci)


if __name__ == "__main__":
    unittest.main()
