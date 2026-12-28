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
CARGO_RUNTIME_TREE = notices.cargo_runtime_tree
TARGET = "x86_64-unknown-linux-gnu"


class ThirdPartyNoticesTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.package_root = self.root / "registry" / "alpha-1.0.0"
        self.package_root.mkdir(parents=True)
        self.license_path = self.package_root / "LICENSE_MIT"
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
        self.catalog = {"packages": [self.package, self.root_package]}
        self.tree_output = (
            f"iris-ui-shell v0.4.0 ({self.root_package['manifest_path']})|\nalpha v1.0.0|\n")
        self.data = {
            "crates": [
                {"package": self.package, "license": "MIT"},
                {"package": self.root_package, "license": "Ignore"},
            ],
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
            "schema": 3, "clarifications": [], "public_dedications": [], "unresolved": [],
        }), encoding="utf-8")
        self.crate_patch = patch.object(notices, "CRATE_CONFIG", self.crate_config)
        self.crate_patch.start()
        self.addCleanup(self.crate_patch.stop)
        self.licenses_dir = self.root / "licenses"
        self.licenses_dir.mkdir()
        self.license_dir_patch = patch.object(notices, "LICENSES_DIR", self.licenses_dir)
        self.license_dir_patch.start()
        self.addCleanup(self.license_dir_patch.stop)
        self.font_patch = patch.object(notices, "FONT_NOTICES", (
            ("Example Font", "font.txt", "font.txt", notices.sha256(self.font_path.read_bytes())),
        ))
        self.font_patch.start()
        self.addCleanup(self.font_patch.stop)
        self.tree_patch = patch.object(notices, "cargo_runtime_tree", return_value=self.tree_output)
        self.tree_patch.start()
        self.addCleanup(self.tree_patch.stop)

    def test_render_includes_target_packages_license_notice_and_font(self):
        header = b"// Redistribution terms\n"
        (self.package_root / "math.rs").write_bytes(header + b"fn implementation() {}")
        policy = json.loads(notices.POLICY.read_text(encoding="utf-8"))
        policy["cargo_embedded_notices"]["alpha"] = dict(
            version="1.0.0", files={"math.rs": notices.sha256(header)}, header_lines={"math.rs": 1})
        path = self.root / "policy.json"
        path.write_text(json.dumps(policy), encoding="utf-8")
        with patch.object(notices, "POLICY", path):
            document, manifest = notices.render(self.data, TARGET, self.tree_output)
        self.assertIn(header, document)
        self.assertNotIn(b"fn implementation", document)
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

    def test_embedded_vendor_license_is_pinned_and_selection_is_reported(self):
        copying = b"Dual license: AFL-2.1 or GPL-2.0-or-later\n"
        (self.package_root / "vendor" / "dbus").mkdir(parents=True)
        (self.package_root / "vendor" / "dbus" / "COPYING").write_bytes(copying)
        policy = json.loads(notices.POLICY.read_text(encoding="utf-8"))
        policy["allowed_licenses"].append("AFL-2.1")
        policy["cargo_embedded_notices"]["alpha"] = {
            "version": "1.0.0",
            "files": {"vendor/dbus/COPYING": notices.sha256(copying)},
            "license_choice": "AFL-2.1",
            "source_note": "Iris uses the vendored source under AFL-2.1.",
        }
        path = self.root / "policy.json"
        path.write_text(json.dumps(policy), encoding="utf-8")
        with patch.object(notices, "POLICY", path):
            document, manifest = notices.render(self.data, TARGET, self.tree_output)
        text = document.decode("utf-8")
        self.assertIn(copying.decode(), text)
        self.assertIn("Selected license for vendored source: AFL-2.1", text)
        self.assertEqual(
            next(row for row in manifest["package_notices"]
                 if row["file"] == "Vendored source license selection")["name"],
            "alpha",
        )

        policy["cargo_embedded_notices"]["alpha"]["license_choice"] = "GPL-2.0-or-later"
        path.write_text(json.dumps(policy), encoding="utf-8")
        with patch.object(notices, "POLICY", path), self.assertRaisesRegex(
                ValueError, "invalid embedded source license selection"):
            notices.render(self.data, TARGET, self.tree_output)

        policy["cargo_embedded_notices"]["alpha"]["license_choice"] = "AFL-2.1"
        path.write_text(json.dumps(policy), encoding="utf-8")
        (self.package_root / "vendor" / "dbus" / "COPYING").write_bytes(b"changed")
        with patch.object(notices, "POLICY", path), self.assertRaisesRegex(
                ValueError, "changed embedded notice"):
            notices.render(self.data, TARGET, self.tree_output)

    def test_canonical_public_dedication_is_allowed_only_for_an_exact_declaration(self):
        self.license_path.unlink()
        self.package.update(license="CC0-1.0", repository="https://github.com/example/alpha")
        self.data["licenses"][0].update(
            id="CC0-1.0", text="CC0 dedication text\n", source_path=None)
        self.crate_config.write_text(json.dumps({"schema": 3, "clarifications": [],
            "public_dedications": [{
                "package": "alpha", "version": "1.0.0", "targets": [TARGET],
                "repository": "https://github.com/example/alpha", "package_commit": None,
                "registry_checksum": self.registry_checksum, "license_id": "CC0-1.0",
                "declared_expression": "CC0-1.0",
            }], "unresolved": []}), encoding="utf-8")
        document, manifest = notices.render(self.data, TARGET, self.tree_output)
        row = manifest["license_texts"][0]
        self.assertEqual(row["source_kind"], "canonical-public-dedication")
        self.assertEqual(row["source_sha256"], row["sha256"])
        self.assertIn("Canonical public-dedication text for the exact Cargo-declared license.",
                      document.decode("utf-8"))
        self.assertEqual(manifest["public_dedications"][0]["license_id"], "CC0-1.0")

    def test_shared_apache_fallback_needs_each_grant_and_complete_terms(self):
        terms = "Full terms"
        grant = "Copyright beta. Apache grant."
        evidence = {"terms_sha256": notices.sha256(terms.encode()),
                    "grant_sha256": {"beta-1": notices.sha256(grant.encode())},
                    "mit_alternative_sha256": {}}
        packages = {name: dict(name=name, version="1", declared_license="Apache-2.0")
                    for name in ("alpha", "beta")}
        roots = {name: self.root / name for name in packages}
        for root in roots.values():
            root.mkdir()
        row = {"used_by": [{"crate": {"id": name}} for name in packages]}
        (roots["beta"] / "LICENSE").write_text(grant, encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "alpha-1"):
            notices.apache_package_rows(row, packages, roots, evidence)
        (roots["alpha"] / "LICENSE").write_text(terms, encoding="utf-8")
        resolved = notices.apache_package_rows(row, packages, roots, evidence)
        self.assertEqual({r["text"]: r["used_by"] for r in resolved},
                         {terms: row["used_by"], grant: row["used_by"][1:]})
        (roots["beta"] / "LICENSE").write_text("different grant", encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "beta-1"):
            notices.apache_package_rows(row, packages, roots, evidence)

    def test_unresolved_pinned_crate_is_named_and_rejected(self):
        self.license_path.unlink()
        commit = "b" * 40
        self.package.update(repository="https://github.com/example/alpha")
        (self.package_root / ".cargo_vcs_info.json").write_text(
            json.dumps({"git": {"sha1": commit}}), encoding="utf-8")
        self.crate_config.write_text(json.dumps({"schema": 3, "clarifications": [],
            "public_dedications": [], "unresolved": [{
                "package": "alpha", "version": "1.0.0", "targets": [TARGET],
                "repository": "https://github.com/example/alpha", "package_commit": commit,
                "registry_checksum": self.registry_checksum, "license_id": "MIT",
                "declared_expression": "MIT", "reason": "Upstream has no version-bound MIT notice.",
            }]}), encoding="utf-8")
        self.data["licenses"][0].update(text="Canonical MIT terms\n", source_path=None)
        with self.assertRaisesRegex(ValueError, "alpha 1.0.0: Upstream has no version-bound MIT notice"):
            notices.render(self.data, TARGET, self.tree_output)

    def test_shared_text_requires_matching_bytes_in_each_runtime_package(self):
        row = self.data["licenses"][0]
        for name in ("build", "beta"):
            root = self.root / name
            root.mkdir()
            package = dict(self.package, name=name, id=self.package_id.replace("alpha", name),
                           manifest_path=str(root / "Cargo.toml"))
            self.data["crates"].append({"package": package, "license": "MIT"})
            row["used_by"].append({"crate": package})
            (root / "COPYING").write_bytes(self.license_path.read_bytes())
        tree = self.tree_output + "beta v1.0.0|\n"
        row["source_path"] = str(self.root / "build/COPYING")
        _, manifest = notices.render(self.data, TARGET, tree)
        self.assertEqual(manifest["license_texts"][0]["package_ids"], [self.package_id, package["id"]])
        (self.root / "beta/COPYING").write_bytes(b"different holder")
        self.data["licenses"].append(dict(row, source_path=None, text="Canonical MIT terms"))
        self.license_path.unlink()
        with self.assertRaises(ValueError) as caught:
            notices.render(self.data, TARGET, tree)
        message = str(caught.exception)
        self.assertIn("matching MIT license file for beta 1.0.0", message)
        for name in ("alpha", "beta"):
            self.assertIn(f"MIT: no package or pinned local source for {name} 1.0.0", message)
        self.assertNotIn("build 1.0.0", message)

    def test_unresolved_license_template_fails_closed(self):
        text = "Copyright (c) <year> <copyright holders>"
        self.license_path.write_text(text, encoding="utf-8")
        self.data["licenses"][0]["text"] = text
        with self.assertRaisesRegex(ValueError, "unresolved license placeholder.*alpha 1.0.0"):
            notices.render(self.data, TARGET, self.tree_output)

    def test_unverified_notices_include_cargo_about_stderr(self):
        text = "Copyright (c) <year> <copyright holders>"
        self.license_path.write_text(text, encoding="utf-8")
        self.data["licenses"][0]["text"] = text
        with self.assertRaisesRegex(ValueError, "cargo-about stderr: warning: example git fetch failed"):
            notices.render(self.data, TARGET, self.tree_output,
                           "warning: example git fetch failed\n")

    def test_package_without_any_license_text_is_rejected(self):
        self.data["licenses"][0]["used_by"] = []
        with self.assertRaisesRegex(ValueError, "license text or package attribution is missing"):
            notices.render(self.data, TARGET, self.tree_output)

    def test_license_attribution_cannot_escape_cargo_about_catalog(self):
        self.data["licenses"][0]["used_by"][0]["crate"]["id"] = "registry+other#rogue@1.0.0"
        with self.assertRaisesRegex(ValueError, "unknown package: alpha 1.0.0"):
            notices.render(self.data, TARGET, self.tree_output)

    def test_runtime_graph_uses_only_product_tree_packages(self):
        graph = {"packages": [
            dict(self.package),
            {"id": "registry+example#build-only@1.0.0", "name": "build-only", "version": "1.0.0",
             "source": "registry+example"},
            {"id": "registry+example#macro@1.0.0", "name": "macro", "version": "1.0.0",
             "source": "registry+example"},
            {"id": "registry+example#macro-dep@1.0.0", "name": "macro-dep", "version": "1.0.0",
             "source": "registry+example"},
            {"id": "registry+example#other-target@1.0.0", "name": "other-target", "version": "1.0.0",
             "source": "registry+example"},
        ], "resolve": {"root": self.root_id}}
        tree = (
            f"iris-ui-shell v0.4.0 ({self.root_package['manifest_path']})|\n"
            "iris-auth v0.4.0 (/fixture/crates/auth)|\n"
            "alpha v1.0.0|\n"
        )
        self.assertEqual(notices.runtime_external_package_ids(graph, tree), {self.package_id})

    def test_runtime_graph_rejects_unknown_or_ambiguous_tree_packages(self):
        root = f"iris-ui-shell v0.4.0 ({self.root_package['manifest_path']})|\n"
        with self.assertRaisesRegex(ValueError, "does not contain the Iris root"):
            notices.runtime_external_package_ids(self.catalog, "alpha v1.0.0|\n")
        with self.assertRaisesRegex(ValueError, "absent from cargo-about catalog: rogue 1.0.0"):
            notices.runtime_external_package_ids(
                self.catalog, root + "rogue v1.0.0|\n")
        duplicate = dict(self.package, id="registry+other#alpha@1.0.0",
                         source="registry+other")
        catalog = dict(self.catalog, packages=[*self.catalog["packages"], duplicate])
        with self.assertRaisesRegex(ValueError, "ambiguous Cargo product tree package identity"):
            notices.runtime_external_package_ids(catalog, root + "alpha v1.0.0|\n")

    def test_runtime_tree_is_rooted_and_target_filtered(self):
        completed = notices.subprocess.CompletedProcess(
            ["cargo", "tree"], 0, stdout=b"root\n", stderr=b"")
        manifest = self.root / "workspace" / "crates" / "ui-shell" / "Cargo.toml"
        with patch.object(notices, "MANIFEST", manifest), \
             patch.object(notices.subprocess, "run", return_value=completed) as run:
            self.assertEqual(CARGO_RUNTIME_TREE(TARGET), "root\n")
        argv = run.call_args.args[0]
        self.assertEqual(argv[argv.index("--target") + 1], TARGET)
        self.assertEqual(argv[argv.index("--edges") + 1], "normal,no-proc-macro")
        self.assertEqual(argv[argv.index("--package") + 1], "iris-ui-shell")
        self.assertEqual(argv[argv.index("--manifest-path") + 1], "workspace/crates/ui-shell/Cargo.toml")
        self.assertIn("--locked", argv)
        self.assertIn("--offline", argv)

    def test_runtime_tree_failure_is_not_ignored(self):
        failed = notices.subprocess.CompletedProcess(
            ["cargo", "tree"], 1, stdout=b"", stderr=b"dependency resolution failed")
        manifest = self.root / "workspace" / "crates" / "ui-shell" / "Cargo.toml"
        with patch.object(notices, "MANIFEST", manifest), \
             patch.object(notices.subprocess, "run", return_value=failed):
            with self.assertRaisesRegex(ValueError, "Cargo product dependency graph failed"):
                CARGO_RUNTIME_TREE(TARGET)

    def test_local_clarification_is_pinned_to_published_crate_bytes(self):
        target = "aarch64-apple-darwin"
        package_root = self.root / "registry" / "alpha-1.0.0"
        source_text = "Apache License\nVersion 2.0\n"
        commit = "a" * 40
        repository = "https://github.com/example/alpha"
        source_sha = notices.sha256(source_text.encode())
        self.license_path.unlink()
        (package_root / ".cargo_vcs_info.json").write_text(
            json.dumps({"git": {"sha1": commit}, "path_in_vcs": "alpha"}), encoding="utf-8")
        self.package.update(repository=repository, license="Apache-2.0  OR  MIT")
        source_commit = "c" * 40
        config = {"schema": 3, "clarifications": [{
            "package": "alpha", "version": "1.0.0", "declared_expression": "Apache-2.0 OR MIT",
            "license_id": "Apache-2.0", "targets": [target], "repository": repository,
            "package_commit": commit, "registry_checksum": self.registry_checksum,
            "source_commit": source_commit, "source_note": "later license source", "required_feature": "std",
            "file": "alpha/LICENSE-APACHE", "sha256": source_sha,
            "source_kind": "pinned-local", "package_file": None,
        }], "public_dedications": [], "unresolved": []}
        self.crate_config.write_text(json.dumps(config), encoding="utf-8")
        self.data["licenses"] = [{
            "id": "Apache-2.0", "text": source_text, "source_path": "alpha/LICENSE-APACHE",
            "used_by": [{"crate": {"id": self.package_id, "name": "alpha", "version": "1.0.0"}}],
        }]
        with self.assertRaisesRegex(ValueError, "requires feature std"):
            notices.cargo_about_config(target, self.tree_output)
        (self.licenses_dir / f"{source_sha}.txt").write_text(source_text, encoding="utf-8")
        conf = notices.cargo_about_config(target, self.tree_output.rstrip() + "default,std")
        parsed = tomllib.loads(conf)
        self.assertEqual(parsed["alpha"]["clarify"]["license"], "Apache-2.0")
        self.assertNotIn("git", parsed["alpha"]["clarify"])
        self.assertNotIn("override-git-commit", parsed["alpha"]["clarify"])
        self.assertEqual(parsed["alpha"]["clarify"]["files"][0], {
            "path": str(self.licenses_dir / f"{source_sha}.txt"), "checksum": source_sha,
        })
        packages, license_texts, clarifications, public_dedications, _catalog = notices.parse_about_data(
            self.data, target, self.tree_output)
        self.assertEqual(packages[0]["license_ids"], ["Apache-2.0"])
        self.assertEqual(packages[0]["declared_license"], "Apache-2.0 OR MIT")
        self.assertEqual(license_texts[0]["source_kind"], "pinned-local")
        self.assertEqual(clarifications[0]["package_commit"], commit)
        self.assertEqual(clarifications[0]["source_commit"], source_commit)
        self.assertEqual(clarifications[0]["sha256"], source_sha)
        self.assertEqual(public_dedications, [])

        pin = config["clarifications"][0]
        pin["inherited_sha256"] = "d" * 64
        self.crate_config.write_text(json.dumps(config), encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "missing inherited license text"):
            notices.parse_about_data(self.data, target, self.tree_output)
        del pin["inherited_sha256"]


    def test_packaged_clarification_uses_exact_resolved_file(self):
        target = "aarch64-apple-darwin"
        text = "Apache license from resolved package\r\nCopyright alpha\r\n"
        path = self.package_root / "LICENSE-APACHE"
        path.write_bytes(text.encode())
        digest = notices.sha256(path.read_bytes())
        commit = "a" * 40
        repository = "https://github.com/example/alpha"
        (self.package_root / ".cargo_vcs_info.json").write_text(
            json.dumps({"git": {"sha1": commit}}), encoding="utf-8")
        self.package.update(repository=repository, license="Apache-2.0 OR MIT")
        config = {"schema": 3, "clarifications": [{
            "package": "alpha", "version": "1.0.0", "declared_expression": "Apache-2.0 OR MIT",
            "license_id": "Apache-2.0", "targets": [target], "repository": repository,
            "package_commit": commit, "registry_checksum": self.registry_checksum,
            "source_commit": commit, "source_note": "Use the exact packaged license bytes.",
            "file": "alpha/LICENSE-APACHE", "sha256": digest,
            "source_kind": "package-file", "package_file": "LICENSE-APACHE",
        }], "public_dedications": [], "unresolved": []}
        self.crate_config.write_text(json.dumps(config), encoding="utf-8")
        output = notices.cargo_about_config(target, self.tree_output)
        parsed = tomllib.loads(output)
        self.assertEqual(parsed["alpha"]["clarify"]["files"][0], {
            "path": "LICENSE-APACHE", "checksum": digest,
        })
        self.data["licenses"] = [{
            "id": "Apache-2.0", "text": text, "source_path": "LICENSE-APACHE",
            "used_by": [{"crate": {"id": self.package_id, "name": "alpha", "version": "1.0.0"}}],
        }]
        packages, license_texts, clarifications, _, _ = notices.parse_about_data(
            self.data, target, self.tree_output)
        self.assertEqual(license_texts[0]["source_kind"], "package-file")
        self.assertEqual(clarifications[0]["source_kind"], "package-file")
        self.assertEqual(clarifications[0]["package_file"], "LICENSE-APACHE")
        path.write_bytes(b"changed package license")
        with self.assertRaisesRegex(ValueError, "packaged license differs from pinned source"):
            notices.target_clarifications(target, self.catalog)

    def test_local_clarification_refuses_changed_published_commit(self):
        target = "aarch64-apple-darwin"
        self.license_path.unlink()
        (self.package_root / ".cargo_vcs_info.json").write_text(
            json.dumps({"git": {"sha1": "b" * 40}}), encoding="utf-8")
        self.package["repository"] = "https://github.com/example/alpha"
        self.package["license"] = "Apache-2.0 OR MIT"
        self.crate_config.write_text(json.dumps({"schema": 3, "clarifications": [{
            "package": "alpha", "version": "1.0.0", "declared_expression": "Apache-2.0 OR MIT",
            "license_id": "Apache-2.0", "targets": [target], "repository": self.package["repository"],
            "package_commit": "a" * 40, "registry_checksum": self.registry_checksum,
            "source_commit": "a" * 40, "source_note": "", "file": "alpha/LICENSE-APACHE",
            "sha256": "c" * 64, "source_kind": "pinned-local", "package_file": None,
        }], "public_dedications": [], "unresolved": []}), encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "Cargo package commit changed"):
            notices.target_clarifications(target, self.catalog)

    def test_font_source_is_hash_pinned(self):
        self.font_path.write_text("changed font text\n", encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "pinned bytes"):
            notices.load_font_notices()

    def test_cargo_about_http_failure_is_rejected_without_retry(self):
        output = self.root / "about.json"
        calls = []

        def run(argv, **kwargs):
            calls.append(argv)
            output.write_text(json.dumps({"licenses": []}), encoding="utf-8")
            return notices.subprocess.CompletedProcess(
                argv, 0, stdout=b"", stderr=b"failed to send request: http status: 503")

        with patch.object(notices.subprocess, "run", side_effect=run):
            with self.assertRaisesRegex(ValueError, "retrieval failed over HTTP"):
                notices.run_json(["cargo", "about", "generate"], output)
        self.assertEqual(len(calls), 1)

    def test_cargo_about_data_runs_offline(self):
        seen = {}

        def run(argv, **kwargs):
            seen["argv"] = argv
            Path(argv[argv.index("--output-file") + 1]).write_text(
                json.dumps({"licenses": []}), encoding="utf-8")
            return notices.subprocess.CompletedProcess(argv, 0, stdout=b"", stderr=b"")

        with patch.object(notices.subprocess, "run", side_effect=run):
            data, stderr = notices.cargo_about_data(TARGET, self.tree_output)
        self.assertEqual(data, {"licenses": []})
        self.assertEqual(stderr, "")
        self.assertIn("--offline", seen["argv"])
        self.assertIn("--locked", seen["argv"])

    def test_every_pinned_clarification_has_verified_local_text(self):
        repo = SCRIPT.parent.parent
        config = json.loads((repo / "packaging/third-party-notices/crates.json").read_text(encoding="utf-8"))
        digests = {row["sha256"] for row in config["clarifications"]
                   if row["source_kind"] == "pinned-local"}
        self.assertTrue(digests)
        with patch.object(notices, "LICENSES_DIR", repo / "packaging/third-party-notices/licenses"):
            for digest in digests:
                self.assertTrue(notices.pinned_license_path(digest).is_file())

    def test_cargo_authors_are_not_used_as_copyright_evidence(self):
        self.package["authors"] = ["Alpha Author"]
        document, manifest = notices.render(self.data, TARGET, self.tree_output)
        self.assertNotIn("Alpha Author", document.decode("utf-8"))
        self.assertNotIn("authors", manifest["packages"][0])

    def test_about_config_rejects_clarification_outside_the_target_graph(self):
        row = {
            "package": "alpha", "version": "1.0.0", "targets": [TARGET],
            "repository": "https://github.com/example/alpha", "package_commit": "a" * 40,
            "registry_checksum": self.registry_checksum, "source_commit": "a" * 40,
            "file": "alpha/LICENSE", "sha256": "c" * 64, "license_id": "MIT",
            "declared_expression": "MIT", "source_note": "", "source_kind": "pinned-local",
            "package_file": None,
        }
        self.crate_config.write_text(json.dumps({"schema": 3, "clarifications": [row],
                                                 "public_dedications": [], "unresolved": []}),
                                    encoding="utf-8")
        root_only = f"iris-ui-shell v0.4.0 ({self.root_package['manifest_path']})|\n"
        with self.assertRaisesRegex(ValueError, "pinned Cargo clarification is absent from target graph"):
            notices.cargo_about_config(TARGET, root_only)
        with self.assertRaisesRegex(ValueError, "unpinned package: alpha 2.0.0"):
            notices.cargo_about_config(TARGET, self.tree_output + "alpha v2.0.0|\n")

    def test_about_config_uses_release_policy_and_allows_pinned_git_clarification(self):
        config = notices.cargo_about_config(TARGET, self.tree_output)
        policy = json.loads((SCRIPT.parent / "release-policy.json").read_text(encoding="utf-8"))
        parsed = tomllib.loads(config)
        self.assertEqual(parsed["targets"], [TARGET])
        self.assertTrue(parsed["ignore-build-dependencies"])
        self.assertTrue(parsed["ignore-dev-dependencies"])
        self.assertFalse(parsed["ignore-transitive-dependencies"])
        self.assertEqual(parsed["private"], {"ignore": True})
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
        self.assertIn('"--offline"', inspect.getsource(notices.cargo_about_data))

    def test_artifact_path_rejects_traversal(self):
        with self.assertRaisesRegex(ValueError, "unsafe"):
            notices.safe_artifact_path("Iris/../outside.txt")
        self.assertEqual(notices.safe_artifact_path("Iris/THIRD-PARTY-NOTICES.txt"),
                         "Iris/THIRD-PARTY-NOTICES.txt")

    def test_generate_binds_written_file_to_manifest(self):
        output = self.root / "stage" / "THIRD-PARTY-NOTICES.txt"
        manifest_path = self.root / "evidence" / "notices.json"
        with patch.object(notices, "cargo_about_data", return_value=(self.data, "")):
            manifest = notices.generate(TARGET, output, manifest_path,
                                        "Iris.AppDir/usr/share/doc/iris/THIRD-PARTY-NOTICES.txt")
        self.assertEqual(manifest["artifact_path"], "Iris.AppDir/usr/share/doc/iris/THIRD-PARTY-NOTICES.txt")
        self.assertEqual(manifest["artifact_sha256"], notices.sha256(output.read_bytes()))
        self.assertEqual(json.loads(manifest_path.read_text(encoding="utf-8")), manifest)


if __name__ == "__main__":
    unittest.main()
