#!/usr/bin/env python3
"""Registry-pin evidence for the Iris JPEG 2000 decoder route and input guard.

Iris decodes JPEG 2000 with the pure-Rust `openjpeg2-pure-rs` crate (`openjp2`);
`jpeg2k` remains only a dev-dependency for fixture generation. No C decoder is
vendored, patched or statically linked. This checks that every Cargo.lock
pinning either crate (including the detached Windows prototype workspace) pins
the unmodified crates.io crates by checksum, that no in-repo copy or path patch
remains, and that the Rust TLM/SOT guard and its tests remain wired into CI. It
also checks that the font notices, the SPDX MIT notice for the pinned `block`
fork and the packaged cryoglyph license texts reach the Linux, macOS and Windows
release notice sets with unchanged bytes. The notice pins come from the single
`scripts/linux-ffmpeg.py::RUST_NOTICES` table. JPEG XR moved from a vendored
jxrlib copy to released jxr 0.5.2, so its jxrlib BSD notice is no longer staged.
This is
configuration evidence, not execution evidence: it does not establish that an
advisory proof of concept was reproduced or that a particular input is safe.
"""

from pathlib import Path
import hashlib
import importlib.util
import json
import os
import re
import tempfile
import unittest
from unittest import mock

root = Path(__file__).resolve().parents[1]
registry_source = "registry+https://github.com/rust-lang/crates.io-index"
pinned = {
    "jpeg2k": ("0.11.0", "c8e4eea66cd0363fb2048d457f732a5d8a1bbbb2451e8db0bff7c4860defcafb"),
    "openjp2": ("0.7.2", "c41f2738518a4f8a8c6a9816b1b70b37511bc6f9f04d4f72230326f6abf3d489"),
    "openjp2-ctypes": ("0.7.2", "fc7650425b4f7e4c514e4a6ccaa2c26612f935d0826d2ee5426635d3844a8361"),
    "openjpeg2-pure-rs": ("0.1.1", "70cbec9906e23f99197f321718ce1f7e2fccd455e45c5b3f7d2bf5d7b635f192"),
}
SPDX_MIT_BODY = """MIT License

Copyright (c) Steven Sheldon

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
"""


def load_module(relative):
    spec = importlib.util.spec_from_file_location(relative, root / relative)
    loaded = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(loaded)
    return loaded


def read(relative):
    return (root / relative).read_text(encoding="utf-8")


def package_block(lock_text, name):
    pattern = (
        r'\[\[package\]\]\nname = "' + re.escape(name) + r'"\n'
        r'(.*?)(?=\n\[\[package\]\]|\Z)'
    )
    match = re.search(pattern, lock_text, re.S)
    return match.group(0) if match else ""


def patch_section():
    manifest = read("Cargo.toml")
    match = re.search(r"\[patch\.crates-io\]\n(.*?)(?=\n\[|\Z)", manifest, re.S)
    return match.group(1) if match else ""


def jpeg2k_lockfiles():
    """Every Cargo.lock pinning a JPEG 2000 decoder crate, including detached workspaces."""
    found = []
    for path in root.rglob("Cargo.lock"):
        if "target" in path.parts:
            continue
        text = path.read_text(encoding="utf-8")
        if 'name = "jpeg2k"' in text or 'name = "openjpeg2-pure-rs"' in text:
            found.append(path)
    return sorted(found)


def cached_crate(name, version):
    homes = []
    cargo_home = os.environ.get("CARGO_HOME")
    if cargo_home:
        homes.append(Path(cargo_home))
    homes.append(Path.home() / ".cargo")
    for home in homes:
        for candidate in home.glob(f"registry/cache/*/{name}-{version}.crate"):
            if candidate.is_file():
                return candidate
    return None


class Jpeg2kRegistryRoute(unittest.TestCase):
    def test_no_in_repo_copy_or_path_patch(self):
        for name in ("openjpeg-sys", "jpeg2k", "openjp2"):
            self.assertFalse(
                (root / "vendor" / name).exists(),
                f"vendored {name} copy is still present",
            )
        self.assertFalse(
            (root / "scripts/test-openjpeg-backport.py").exists(),
            "old vendored-backport check is still present",
        )
        patch = patch_section().lower()
        for name in ("openjpeg", "jpeg2k", "openjp2"):
            self.assertNotIn(name, patch)

        manifests = [root / "Cargo.toml"]
        manifests.extend(sorted((root / "crates").glob("*/Cargo.toml")))
        manifests.extend(sorted((root / "vendor").glob("*/Cargo.toml")))
        for manifest in manifests:
            text = manifest.read_text(encoding="utf-8")
            for name in ("openjpeg-sys", "jpeg2k", "openjp2"):
                self.assertIsNone(
                    re.search(rf'{name}\s*=\s*\{{[^}}]*\bpath\s*=', text),
                    f"{manifest.relative_to(root)} patches {name} to a local path",
                )

    def test_every_lockfile_pins_pure_rust_registry_crates(self):
        locks = jpeg2k_lockfiles()
        self.assertIn(root / "prototype/windows-ffmpeg/preview-smoke/Cargo.lock", locks,
                      "detached preview-smoke lockfile is not covered")
        self.assertGreaterEqual(len(locks), 4)
        for lock in locks:
            with self.subTest(lock=str(lock.relative_to(root))):
                lock_text = lock.read_text(encoding="utf-8")
                self.assertNotIn('name = "openjpeg-sys"', lock_text,
                                 "C decoder is still in the lockfile")
                self.assertIn('name = "openjpeg2-pure-rs"', lock_text,
                              "pure-Rust decoder is not pinned")
                for name, (version, sha256) in pinned.items():
                    block = package_block(lock_text, name)
                    if not block:
                        # Fixture-generation crates may be absent from detached workspaces.
                        self.assertNotEqual(name, "openjpeg2-pure-rs")
                        continue
                    self.assertIn(f'version = "{version}"', block, f"{name} version")
                    self.assertIn(f'source = "{registry_source}"', block, f"{name} source")
                    self.assertIn(f'checksum = "{sha256}"', block, f"{name} checksum")
                    self.assertNotIn("path", block, f"{name} path patch")

    def test_cached_crates_match_pinned_checksums(self):
        for name, (version, sha256) in pinned.items():
            crate = cached_crate(name, version)
            if crate is None:
                continue
            self.assertEqual(
                hashlib.sha256(crate.read_bytes()).hexdigest(), sha256, name
            )

    def test_rust_guard_and_ci_wiring_present(self):
        modern_image = read("crates/thumb-preview/src/modern_image.rs") + "".join(
            path.read_text(encoding="utf-8")
            for path in sorted((root / "crates/thumb-preview/src/modern_image").rglob("*.rs"))
        )
        for name in (
            "fn j2k_tlm_sot_consistent",
            "fn read_tlm",
            "fn jpeg2000_codestream",
            "fn tlm_sot_inconsistency_is_rejected_before_decode",
            "fn tlm_sot_consistent_pair_is_accepted",
            "fn tlm_absent_codestream_is_preserved",
        ):
            self.assertIn(name, modern_image, f"{name} is missing from the Rust guard")
        self.assertIn("if !j2k_tlm_sot_consistent(data)", modern_image)

        ci = read(".github/workflows/ci.yml")
        self.assertIn("JPEG 2000 registry route guard regression", ci)
        self.assertIn("python3 scripts/test-jpeg2k-route.py", ci)
        self.assertNotIn("test-openjpeg-backport.py", ci)
        self.assertNotIn("vendor/openjpeg-sys", read(".gitattributes"))
        self.assertNotIn("vendor/openjpeg-sys", read("docs/architecture.md"))


class JxrReleaseRoute(unittest.TestCase):
    """JPEG XR must use released jxr, never a third-party vendor copy."""

    def test_no_vendor_copy_or_patch(self):
        self.assertFalse((root / "vendor/jpegxr").exists())
        self.assertFalse(any((root / "vendor").glob("jxr*")))
        guard = load_module("scripts/test-jxr-vendor-hardening.py")
        for relative, text in guard.patch_sources(read("Cargo.toml"), "Cargo.toml").items():
            self.assertNotEqual(relative, "jpegxr")
        manifests = [root / "Cargo.toml", *sorted((root / "crates").glob("*/fuzz/Cargo.toml"))]
        for manifest in manifests:
            relative = manifest.relative_to(root).as_posix()
            self.assertNotIn("jpegxr", guard.patch_sources(manifest.read_text(), relative))
        for name, version, checksum in (
            ("jxr", guard.jxr_version, guard.jxr_checksum),
            ("jxr-native", guard.jxr_version, guard.jxr_native_checksum),
        ):
            block = package_block(read("Cargo.lock"), name)
            self.assertIn(f'version = "{version}"', block)
            self.assertIn(f'source = "{registry_source}"', block)
            self.assertIn(f'checksum = "{checksum}"', block)

    def test_every_lockfile_uses_the_local_facade(self):
        guard = load_module("scripts/test-jxr-vendor-hardening.py")
        locks = sorted(
            path for path in root.rglob("Cargo.lock")
            if "target" not in path.relative_to(root).parts
        )
        self.assertTrue(locks, "no lockfiles found")
        for lock in locks:
            text = lock.read_text(encoding="utf-8")
            block = package_block(text, "jpegxr")
            if not block:
                continue
            relative = lock.relative_to(root).as_posix()
            self.assertNotIn("source =", block, f"{relative} pins a registry jpegxr")
            self.assertNotIn("checksum =", block, f"{relative} pins a registry jpegxr")
            self.assertIn('"jxr",', block, f"{relative} misses the jxr dependency")
            for name, version, checksum in (
                ("jxr", guard.jxr_version, guard.jxr_checksum),
                ("jxr-native", guard.jxr_version, guard.jxr_native_checksum),
            ):
                pinned = package_block(text, name)
                self.assertIn(f'version = "{version}"', pinned, relative)
                self.assertIn(f'source = "{registry_source}"', pinned, relative)
                self.assertIn(f'checksum = "{checksum}"', pinned, relative)


class ReleaseNoticeSet(unittest.TestCase):
    """The pinned notice bytes reach every shipped notice set."""

    name = "openjpeg2-pure-rs-license.txt"
    sha256 = "a6af136f3e15038a666b61f376612a07d9a4e48cb7c01adbf3e33b3f14ab49b6"
    vendored = "packaging/third-party-notices/openjpeg2-pure-rs-license.txt"
    # One staging table defines the release notice set; do not repeat its pins.
    notices = load_module("scripts/linux-ffmpeg.py").RUST_NOTICES
    # The notices appended after the original four keep their positions.
    notice_sources = {
        relative: relative
        for _, relative, _ in notices
        if Path(relative).name.startswith("cryoglyph-")
    }

    def module(self, relative):
        return load_module(relative)

    def test_vendored_notice_is_the_pinned_upstream_license(self):
        data = (root / self.vendored).read_bytes()
        self.assertEqual(hashlib.sha256(data).hexdigest(), self.sha256)
        for line in (b"2-clauses \n", b"other third \n", b"(CNES), France \n"):
            self.assertIn(line, data, "upstream trailing space changed")
        self.assertTrue(data.endswith(b" */\n"), "upstream final newline changed")

    def test_vendored_font_notices_are_the_pinned_upstream_bytes(self):
        noto = (root / self.notices[1][1]).read_bytes()
        self.assertEqual(hashlib.sha256(noto).hexdigest(), self.notices[1][2])
        self.assertTrue(noto.startswith(
            b"Copyright 2014-2021 Adobe (http://www.adobe.com/), "
            b"with Reserved Font Name 'Source'\n"), "OFL copyright head changed")
        for marker in (b"SIL OPEN FONT LICENSE Version 1.1 - 26 February 2007\n",
                       b"PERMISSION & CONDITIONS\n",
                       b"OTHER DEALINGS IN THE FONT SOFTWARE.\n"):
            self.assertIn(marker, noto, "full OFL 1.1 text changed")
        apache = (root / self.notices[2][1]).read_bytes()
        self.assertEqual(hashlib.sha256(apache).hexdigest(), self.notices[2][2])
        for marker in (b"                                 Apache License\n",
                       b"                           Version 2.0, January 2004\n",
                       b"   APPENDIX: How to apply the Apache License to your work.\n"):
            self.assertIn(marker, apache, "full Apache-2.0 text changed")

    def test_block_notice_is_spdx_mit_with_pinned_attribution(self):
        _, relative, sha256 = self.notices[3]
        self.assertEqual(Path(relative).name, "block-mit.txt")
        data = (root / relative).read_bytes()
        self.assertEqual(hashlib.sha256(data).hexdigest(), sha256)
        self.assertTrue(data.endswith(SPDX_MIT_BODY.encode("utf-8")),
                        "SPDX MIT License text changed")
        text = data.decode("utf-8")
        for marker in ("canonical MIT License text from SPDX",
                       "https://spdx.org/licenses/MIT.html",
                       "Iris-owned Apple", "Blocks ABI glue", "block2 0.6.2",
                       "license = \"MIT\"", "author Steven Sheldon",
                       "author Mads Marquart", "upstream ships a LICENSE file",
                       "not a verbatim upstream LICENSE", "copyright year is asserted"):
            self.assertIn(marker, text, "block notice provenance changed")
        self.assertNotRegex(text, r"\b(?:19|20)\d{2}\b", "invented copyright year")
        self.assertIn("Copyright (c) Steven Sheldon\n".encode("utf-8"), data)

    def test_pinned_license_notices_are_verbatim(self):
        """The four staged notices match their pinned source bytes."""
        ffmpeg = self.module("scripts/linux-ffmpeg.py")
        bundle = self.module("scripts/windows-release-source-bundle.py")
        appended = self.notices[4:]
        self.assertEqual(len(appended), len(self.notice_sources))
        self.assertEqual({relative for _, relative, _ in appended},
                         set(self.notice_sources))
        for name, relative, sha256 in appended:
            with self.subTest(notice=name):
                expected = (root / self.notice_sources[relative]).read_bytes()
                staged = (root / relative).read_bytes()
                self.assertEqual(staged, expected, "staged notice is not verbatim")
                self.assertEqual(hashlib.sha256(expected).hexdigest(), sha256)
                with tempfile.TemporaryDirectory() as temporary:
                    docs = Path(temporary)
                    ffmpeg.stage_rust_notices(docs)
                    self.assertEqual((docs / name).read_bytes(), expected)
                    ffmpeg.check_rust_notices(docs)
                members, inputs = {}, {}
                bundle.add_third_party_notices(members, inputs)
                self.assertEqual(members[name], expected)
                self.assertEqual(inputs["third-party-notices/" + name]["sha256"], sha256)

    def test_pinned_license_notice_staging_refuses_changed_or_absent_source(self):
        """Staging fails closed when a pinned notice source changes or vanishes."""
        ffmpeg = self.module("scripts/linux-ffmpeg.py")
        with tempfile.TemporaryDirectory() as temporary:
            sources = Path(temporary) / "sources"
            docs = Path(temporary) / "docs"
            docs.mkdir()
            for _, relative, _ in ffmpeg.RUST_NOTICES:
                target = sources / relative
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_bytes((root / relative).read_bytes())
            with mock.patch.object(ffmpeg, "ROOT", sources):
                ffmpeg.stage_rust_notices(docs)
                for relative in self.notice_sources:
                    path = sources / relative
                    original = path.read_bytes()
                    with self.subTest(source_absent=relative):
                        path.unlink()
                        with self.assertRaises(FileNotFoundError):
                            ffmpeg.stage_rust_notices(docs)
                        path.write_bytes(original)
                    with self.subTest(source_tampered=relative):
                        path.write_bytes(original + b"tampered")
                        with self.assertRaisesRegex(
                                ValueError, "Rust notice differs from pinned bytes"):
                            ffmpeg.stage_rust_notices(docs)
                        path.write_bytes(original)
                ffmpeg.stage_rust_notices(docs)
            for name, _, _ in self.notices[4:]:
                with self.subTest(staged_absent=name):
                    staged = docs / name
                    staged.unlink()
                    with self.assertRaisesRegex(ValueError, "missing staged Rust notice"):
                        ffmpeg.check_rust_notices(docs)
                    ffmpeg.stage_rust_notices(docs)

    def test_posix_runtime_notice_sets_stage_and_verify_exact_bytes(self):
        ffmpeg = self.module("scripts/linux-ffmpeg.py")
        source = read("scripts/macos-ffmpeg.py")
        self.assertIn("common.stage_rust_notices(docs)", source,
                      "macOS bundle does not stage the notice")
        self.assertEqual(source.count("common.check_rust_notices(docs)"), 2,
                         "macOS staging and final audit must both check the notice")
        self.assertEqual(ffmpeg.RUST_NOTICES, self.notices)
        with tempfile.TemporaryDirectory() as temporary:
            docs = Path(temporary)
            ffmpeg.stage_rust_notices(docs)
            for name, relative, _ in self.notices:
                with self.subTest(notice=name):
                    expected = (root / relative).read_bytes()
                    staged = docs / name
                    self.assertEqual(staged.read_bytes(), expected)
                    ffmpeg.check_rust_notices(docs)
                    staged.write_bytes(expected + b"tampered")
                    with self.assertRaisesRegex(ValueError, "staged Rust notice changed"):
                        ffmpeg.check_rust_notices(docs)
                    staged.write_bytes(expected)
            for name, _, _ in self.notices:
                with self.subTest(missing=name):
                    (docs / name).unlink()
                    with self.assertRaisesRegex(ValueError, "missing staged Rust notice"):
                        ffmpeg.check_rust_notices(docs)
                    ffmpeg.stage_rust_notices(docs)

    def test_windows_legal_notice_archive_carries_exact_bytes(self):
        bundle = self.module("scripts/windows-release-source-bundle.py")
        members, inputs = {}, {}
        bundle.add_third_party_notices(members, inputs)
        readme_notices = {item[0] for item in self.notices[:4]}
        for name, relative, sha256 in self.notices:
            with self.subTest(notice=name):
                self.assertIn((name, relative, sha256), bundle.THIRD_PARTY_NOTICES)
                expected = (root / relative).read_bytes()
                self.assertEqual(members[name], expected)
                binding = inputs["third-party-notices/" + name]
                self.assertEqual((binding["sha256"], binding["bytes"]),
                                 (sha256, len(expected)))
                if name in readme_notices:
                    self.assertIn(name, read("packaging/windows/ffmpeg-README.md"))
                else:
                    self.assertIn(name, read("docs/architecture.md"),
                                  "linked vendored notice is not described")

    def test_windows_legal_notice_archive_rejects_tampered_or_missing_bytes(self):
        bundle = self.module("scripts/windows-release-source-bundle.py")
        with tempfile.TemporaryDirectory() as temporary:
            stage = Path(temporary)
            for _, relative, _ in bundle.THIRD_PARTY_NOTICES:
                target = stage / relative
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_bytes((root / relative).read_bytes())
            with mock.patch.object(bundle, "ROOT", stage):
                for name, relative, _ in self.notices:
                    with self.subTest(tamper=name):
                        members, inputs = {}, {}
                        bundle.add_third_party_notices(members, inputs)
                        self.assertEqual(len(members), len(bundle.THIRD_PARTY_NOTICES))
                        path = stage / relative
                        original = path.read_bytes()
                        path.write_bytes(original + b"tampered")
                        with self.assertRaisesRegex(ValueError,
                                                   "third-party notice changed: " + name):
                            bundle.add_third_party_notices({}, {})
                        path.write_bytes(original)
                for name, relative, _ in self.notices:
                    with self.subTest(missing=name):
                        path = stage / relative
                        original = path.read_bytes()
                        path.unlink()
                        with self.assertRaisesRegex(ValueError, "absent or unsupported"):
                            bundle.add_third_party_notices({}, {})
                        path.write_bytes(original)

    def test_posix_native_evidence_maps_the_staged_notice(self):
        # Only the original four notices are listed in the reviewed native
        # evidence mapping; the appended vendored notices are staged as docs.
        suffixes = tuple(Path(relative).name for _, relative, _ in self.notices[:4])
        roots = {"linux": "Iris.AppDir/usr/share/doc/iris/ffmpeg/",
                 "macos": "Iris.app/Contents/Resources/ffmpeg/"}
        for platform, prefix in roots.items():
            mapping = json.loads(read(f"packaging/native-evidence/{platform}-mapping.json"))
            roles = [rule["role"] for rule in mapping["staged_rules"]
                     if rule["path"].endswith("/ffmpeg/*")]
            self.assertEqual(roles, ["evidence"])
            for name in suffixes:
                with self.subTest(platform=platform, notice=name):
                    self.assertIn(prefix + name, mapping["evidence_files"])
                    self.assertIn(name, read(f"packaging/{platform}/ffmpeg-README.md"))


if __name__ == "__main__":
    unittest.main()
