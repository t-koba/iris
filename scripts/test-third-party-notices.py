#!/usr/bin/env python3
"""Contract tests for target-specific dependency notice generation."""
import importlib.util
import json
from pathlib import Path
import tempfile
import tomllib
import unittest
from unittest.mock import patch

SCRIPT = Path(__file__).with_name("third-party-notices.py")
spec = importlib.util.spec_from_file_location("third_party_notices", SCRIPT)
notices = importlib.util.module_from_spec(spec)
spec.loader.exec_module(notices)
TARGET = "x86_64-unknown-linux-gnu"


class ThirdPartyNoticesTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.package_root = self.root / "registry" / "alpha-1.0.0"
        self.package_root.mkdir(parents=True)
        self.license_path = self.package_root / "LICENSE-MIT"
        self.license_text = "MIT license from alpha\nCopyright alpha\n"
        self.license_path.write_text(self.license_text, encoding="utf-8")
        (self.package_root / "NOTICE.md").write_text("alpha redistribution notice\n", encoding="utf-8")
        self.font_path = self.root / "font.txt"
        self.font_path.write_text("font license text\n", encoding="utf-8")
        self.package_id = "registry+https://example.invalid/index#alpha@1.0.0"
        self.registry_checksum = "d" * 64
        (self.root / "Cargo.lock").write_text(
            f'[[package]]\nname = "alpha"\nversion = "1.0.0"\n'
            f'source = "registry+https://example.invalid/index"\nchecksum = "{self.registry_checksum}"\n',
            encoding="utf-8")
        self.package = {
            "id": self.package_id, "name": "alpha", "version": "1.0.0",
            "source": "registry+https://example.invalid/index",
            "manifest_path": str(self.package_root / "Cargo.toml"),
            "authors": ["Alpha Author"], "license": "MIT",
        }
        self.root_id = "path+$WORKSPACE/crates/ui-shell#iris-ui-shell@0.4.0"
        self.root_package = {
            "id": self.root_id, "name": "iris-ui-shell", "version": "0.4.0",
            "source": None, "manifest_path": str(self.root / "workspace/crates/ui-shell/Cargo.toml"),
            "targets": [{"kind": ["bin"]}], "authors": [],
        }
        self.metadata = {
            "packages": [self.package, self.root_package],
            "resolve": {"root": self.root_id, "nodes": [
                {"id": self.root_id, "deps": [{"pkg": self.package_id, "dep_kinds": [{"kind": None}]}]},
                {"id": self.package_id, "deps": []},
            ]},
        }
        self.data = {
            "overview": [{"id": "MIT", "name": "MIT", "count": 1}],
            "licenses": [{
                "id": "MIT", "text": self.license_text, "source_path": str(self.license_path),
                "used_by": [{"crate": {"id": self.package_id, "name": "alpha", "version": "1.0.0"}}],
            }],
        }
        self.root_patch = patch.object(notices, "ROOT", self.root)
        self.root_patch.start()
        self.addCleanup(self.root_patch.stop)
        self.crate_config = self.root / "crates.json"
        self.crate_config.write_text(json.dumps({
            "schema": 2, "clarifications": [], "public_dedications": [], "unresolved": [],
        }), encoding="utf-8")
        self.crate_patch = patch.object(notices, "CRATE_CONFIG", self.crate_config)
        self.crate_patch.start()
        self.addCleanup(self.crate_patch.stop)
        self.font_patch = patch.object(notices, "FONT_NOTICES", (
            ("Example Font", "font.txt", "font.txt", notices.sha256(self.font_path.read_bytes())),
        ))
        self.font_patch.start()
        self.addCleanup(self.font_patch.stop)

    def test_render_includes_target_packages_license_notice_and_font(self):
        document, manifest = notices.render(self.data, self.metadata, TARGET)
        text = document.decode("utf-8")
        self.assertIn("alpha 1.0.0 — MIT", text)
        self.assertNotIn("Alpha Author", text)
        self.assertIn(self.license_text, text)
        self.assertIn("alpha redistribution notice", text)
        self.assertIn("font license text", text)
        self.assertEqual(manifest["packages"], [{
            "id": self.package_id, "name": "alpha", "version": "1.0.0",
            "declared_license": "MIT", "license_ids": ["MIT"],
        }])
        self.assertEqual(manifest["license_texts"][0]["source_kind"], "package-file")
        self.assertEqual(manifest["clarifications"], [])
        self.assertEqual(manifest["artifact_sha256"], notices.sha256(document))
        self.assertEqual(manifest["artifact_bytes"], len(document))

    def test_canonical_public_dedication_is_allowed_only_for_an_exact_declaration(self):
        self.license_path.unlink()
        self.package.update(license="CC0-1.0", repository="https://github.com/example/alpha")
        self.data["licenses"][0].update(
            id="CC0-1.0", text="CC0 dedication text\n", source_path=None)
        self.crate_config.write_text(json.dumps({"schema": 2, "clarifications": [],
            "public_dedications": [{
                "package": "alpha", "version": "1.0.0", "targets": [TARGET],
                "repository": "https://github.com/example/alpha", "package_commit": None,
                "registry_checksum": self.registry_checksum, "license_id": "CC0-1.0",
                "declared_expression": "CC0-1.0",
            }], "unresolved": []}), encoding="utf-8")
        document, manifest = notices.render(self.data, self.metadata, TARGET)
        row = manifest["license_texts"][0]
        self.assertEqual(row["source_kind"], "canonical-public-dedication")
        self.assertEqual(row["source_sha256"], row["sha256"])
        self.assertIn("Canonical public-dedication text for the exact Cargo-declared license.",
                      document.decode("utf-8"))
        self.assertEqual(manifest["public_dedications"][0]["license_id"], "CC0-1.0")

    def test_canonical_mit_text_cannot_replace_missing_package_evidence(self):
        self.license_path.unlink()
        self.data["licenses"][0].update(text="Canonical MIT terms\n", source_path=None)
        with self.assertRaisesRegex(ValueError, "no package or pinned upstream source.*alpha 1.0.0"):
            notices.render(self.data, self.metadata, TARGET)

    def test_unresolved_pinned_crate_is_named_and_rejected(self):
        self.license_path.unlink()
        commit = "b" * 40
        self.package.update(repository="https://github.com/example/alpha")
        (self.package_root / ".cargo_vcs_info.json").write_text(
            json.dumps({"git": {"sha1": commit}}), encoding="utf-8")
        self.crate_config.write_text(json.dumps({"schema": 2, "clarifications": [],
            "public_dedications": [], "unresolved": [{
                "package": "alpha", "version": "1.0.0", "targets": [TARGET],
                "repository": "https://github.com/example/alpha", "package_commit": commit,
                "registry_checksum": self.registry_checksum, "license_id": "MIT",
                "declared_expression": "MIT", "reason": "Upstream has no version-bound MIT notice.",
            }]}), encoding="utf-8")
        self.data["licenses"][0].update(text="Canonical MIT terms\n", source_path=None)
        with self.assertRaisesRegex(ValueError, "alpha 1.0.0: Upstream has no version-bound MIT notice"):
            notices.render(self.data, self.metadata, TARGET)

    def test_block2_release_stays_unresolved_without_version_bound_copyright(self):
        config_path = SCRIPT.parent.parent / "packaging/third-party-notices/crates.json"
        config = json.loads(config_path.read_text(encoding="utf-8"))
        matches = [
            row for row in config["unresolved"]
            if row["package"] == "block2" and row["version"] == "0.6.2"
            and "aarch64-apple-darwin" in row["targets"]
        ]
        self.assertEqual(len(matches), 1)
        self.assertIn("complete attribution", matches[0]["reason"])
        self.assertFalse(any(
            row["package"] == "block2" and row["version"] == "0.6.2"
            for row in config["clarifications"]
        ))

    def test_malloc_buf_0_0_6_stays_unresolved_without_its_own_notice(self):
        config_path = SCRIPT.parent.parent / "packaging/third-party-notices/crates.json"
        config = json.loads(config_path.read_text(encoding="utf-8"))
        matches = [
            row for row in config["unresolved"]
            if row["package"] == "malloc_buf" and row["version"] == "0.0.6"
            and "aarch64-apple-darwin" in row["targets"]
        ]
        self.assertEqual(len(matches), 1)
        self.assertEqual(matches[0]["package_commit"], "a7811e5f4c6f9685dd57ad9bfe34e9bf6b0ba4f9")
        self.assertIn("later 1.0.0 tag", matches[0]["reason"])
        self.assertFalse(any(
            row["package"] == "malloc_buf" and row["version"] == "0.0.6"
            for row in config["clarifications"]
        ))

    def test_package_license_source_must_be_inside_an_attributed_crate(self):
        external = self.root / "outside-license.txt"
        external.write_text("not an alpha license", encoding="utf-8")
        self.data["licenses"][0]["source_path"] = str(external)
        with self.assertRaisesRegex(ValueError, "license source file is missing"):
            notices.render(self.data, self.metadata, TARGET)

    def test_package_license_uses_exact_attributed_file_bytes(self):
        source_text = self.license_path.read_text(encoding="utf-8")
        self.data["licenses"][0]["text"] = "different cargo-about text"
        document, manifest = notices.render(self.data, self.metadata, TARGET)
        row = manifest["license_texts"][0]
        self.assertEqual(row["sha256"], notices.sha256(source_text.encode("utf-8")))
        self.assertEqual(row["source_sha256"], row["sha256"])
        self.assertIn(source_text, document.decode("utf-8"))
        self.assertNotIn("different cargo-about text", document.decode("utf-8"))

    def test_unresolved_license_template_fails_closed(self):
        text = "Copyright (c) <year> <copyright holders>"
        self.license_path.write_text(text, encoding="utf-8")
        self.data["licenses"][0]["text"] = text
        with self.assertRaisesRegex(ValueError, "unresolved license placeholder.*alpha 1.0.0"):
            notices.render(self.data, self.metadata, TARGET)

    def test_package_without_any_license_text_is_rejected(self):
        self.data["licenses"][0]["used_by"] = []
        with self.assertRaisesRegex(ValueError, "license text or package attribution is missing"):
            notices.render(self.data, self.metadata, TARGET)

    def test_license_attribution_cannot_escape_cargo_metadata(self):
        self.data["licenses"][0]["used_by"][0]["crate"]["id"] = "registry+other#rogue@1.0.0"
        with self.assertRaisesRegex(ValueError, "absent from Cargo metadata"):
            notices.render(self.data, self.metadata, TARGET)

    def test_runtime_graph_excludes_build_and_proc_macro_dependencies(self):
        build_id = "registry+example#build-only@1.0.0"
        macro_id = "registry+example#macro@1.0.0"
        macro_dep = "registry+example#macro-dep@1.0.0"
        graph = {"packages": [
            dict(self.root_package), dict(self.package),
            {"id": build_id, "name": "build-only", "source": "registry+example", "targets": [{"kind": ["lib"]}]},
            {"id": macro_id, "name": "macro", "source": "registry+example", "targets": [{"kind": ["proc-macro"]}]},
            {"id": macro_dep, "name": "macro-dep", "source": "registry+example", "targets": [{"kind": ["lib"]}]},
        ], "resolve": {"root": self.root_id, "nodes": [
            {"id": self.root_id, "deps": [
                {"pkg": self.package_id, "dep_kinds": [{"kind": None}]},
                {"pkg": build_id, "dep_kinds": [{"kind": "build"}]},
            ]},
            {"id": self.package_id, "deps": [{"pkg": macro_id, "dep_kinds": [{"kind": None}]}]},
            {"id": build_id, "deps": []},
            {"id": macro_id, "deps": [{"pkg": macro_dep, "dep_kinds": [{"kind": None}]}]},
            {"id": macro_dep, "deps": []},
        ]}}
        self.assertEqual(notices.runtime_external_package_ids(graph), {self.package_id})

    def test_git_clarification_is_pinned_to_published_crate_bytes(self):
        target = "aarch64-apple-darwin"
        package_root = self.root / "registry" / "alpha-1.0.0"
        source_text = "MIT License\nCopyright upstream\n"
        commit = "a" * 40
        repository = "https://github.com/example/alpha"
        source_sha = notices.sha256(source_text.encode())
        self.license_path.unlink()
        (package_root / ".cargo_vcs_info.json").write_text(
            json.dumps({"git": {"sha1": commit}, "path_in_vcs": "alpha"}), encoding="utf-8")
        self.package.update(repository=repository, license="Apache-2.0/MIT")
        source_commit = "c" * 40
        config = {"schema": 2, "clarifications": [{
            "package": "alpha", "version": "1.0.0", "declared_expression": "Apache-2.0 OR MIT",
            "license_id": "Apache-2.0", "targets": [target], "repository": repository,
            "package_commit": commit, "registry_checksum": self.registry_checksum,
            "source_commit": source_commit, "source_note": "later license source",
            "file": "alpha/LICENSE-APACHE", "sha256": source_sha,
        }], "public_dedications": [], "unresolved": []}
        self.crate_config.write_text(json.dumps(config), encoding="utf-8")
        self.data["licenses"] = [{
            "id": "Apache-2.0", "text": source_text, "source_path": "alpha/LICENSE-APACHE",
            "used_by": [{"crate": {"id": self.package_id, "name": "alpha", "version": "1.0.0"}}],
        }]
        conf = notices.cargo_about_config(target, self.metadata)
        parsed = tomllib.loads(conf)
        self.assertEqual(parsed["alpha"]["clarify"]["license"], "Apache-2.0")
        self.assertEqual(parsed["alpha"]["clarify"]["override-git-commit"], source_commit)
        self.assertEqual(parsed["alpha"]["clarify"]["git"][0], {
            "path": "alpha/LICENSE-APACHE", "checksum": source_sha,
        })
        packages, license_texts, clarifications, public_dedications = notices.parse_about_data(
            self.data, self.metadata, target)
        self.assertEqual(packages[0]["license_ids"], ["Apache-2.0"])
        self.assertEqual(packages[0]["declared_license"], "Apache-2.0 OR MIT")
        self.assertEqual(license_texts[0]["source_kind"], "upstream-git")
        self.assertEqual(clarifications[0]["package_commit"], commit)
        self.assertEqual(clarifications[0]["source_commit"], source_commit)
        self.assertEqual(clarifications[0]["sha256"], source_sha)
        self.assertEqual(public_dedications, [])

    def test_git_clarification_refuses_changed_published_commit(self):
        target = "aarch64-apple-darwin"
        self.license_path.unlink()
        (self.package_root / ".cargo_vcs_info.json").write_text(
            json.dumps({"git": {"sha1": "b" * 40}}), encoding="utf-8")
        self.package["repository"] = "https://github.com/example/alpha"
        self.package["license"] = "Apache-2.0/MIT"
        self.crate_config.write_text(json.dumps({"schema": 2, "clarifications": [{
            "package": "alpha", "version": "1.0.0", "declared_expression": "Apache-2.0 OR MIT",
            "license_id": "Apache-2.0", "targets": [target], "repository": self.package["repository"],
            "package_commit": "a" * 40, "registry_checksum": self.registry_checksum,
            "source_commit": "a" * 40, "source_note": "", "file": "alpha/LICENSE-APACHE",
            "sha256": "c" * 64,
        }], "public_dedications": [], "unresolved": []}), encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "Cargo package commit changed"):
            notices.cargo_about_config(target, self.metadata)

    def test_font_source_is_hash_pinned(self):
        self.font_path.write_text("changed font text\n", encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "pinned bytes"):
            notices.load_font_notices()

    def test_cargo_authors_are_not_used_as_copyright_evidence(self):
        self.package["authors"] = ["Alpha Author"]
        document, manifest = notices.render(self.data, self.metadata, TARGET)
        self.assertNotIn("Alpha Author", document.decode("utf-8"))
        self.assertNotIn("authors", manifest["packages"][0])

    def test_about_config_uses_release_policy_and_allows_pinned_git_clarification(self):
        config = notices.cargo_about_config(TARGET, self.metadata)
        policy = json.loads((SCRIPT.parent / "release-policy.json").read_text(encoding="utf-8"))
        parsed = tomllib.loads(config)
        self.assertEqual(parsed["targets"], [TARGET])
        self.assertTrue(parsed["ignore-build-dependencies"])
        self.assertTrue(parsed["ignore-dev-dependencies"])
        self.assertFalse(parsed["ignore-transitive-dependencies"])
        expected = policy["allowed_licenses"] + [
            license_id for license_id in policy["review_licenses"]
            if not license_id.endswith("+")
        ] + [f"{license_id} WITH {exception}"
             for license_id, exception in policy["allowed_with"]]
        expected = list(dict.fromkeys(expected))
        self.assertEqual(parsed["accepted"], expected)
        self.assertNotIn("LGPL-2.0+", parsed["accepted"])
        self.assertIn("LGPL-2.0-or-later", parsed["accepted"])
        import inspect
        self.assertNotIn('"--offline"', inspect.getsource(notices.cargo_about_data))

    def test_artifact_path_rejects_traversal(self):
        with self.assertRaisesRegex(ValueError, "unsafe"):
            notices.safe_artifact_path("Iris/../outside.txt")
        self.assertEqual(notices.safe_artifact_path("Iris/THIRD-PARTY-NOTICES.txt"),
                         "Iris/THIRD-PARTY-NOTICES.txt")

    def test_generate_binds_written_file_to_manifest(self):
        output = self.root / "stage" / "THIRD-PARTY-NOTICES.txt"
        manifest_path = self.root / "evidence" / "notices.json"
        with patch.object(notices, "cargo_about_data", return_value=self.data), \
             patch.object(notices, "cargo_metadata", return_value=self.metadata):
            manifest = notices.generate(TARGET, output, manifest_path,
                                        "Iris.AppDir/usr/share/doc/iris/THIRD-PARTY-NOTICES.txt")
        self.assertEqual(manifest["artifact_path"], "Iris.AppDir/usr/share/doc/iris/THIRD-PARTY-NOTICES.txt")
        self.assertEqual(manifest["artifact_sha256"], notices.sha256(output.read_bytes()))
        self.assertEqual(json.loads(manifest_path.read_text(encoding="utf-8")), manifest)


if __name__ == "__main__":
    unittest.main()
