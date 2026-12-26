#!/usr/bin/env python3
"""Light offline regressions; no native package build or dependency installation."""
import argparse
import contextlib
import copy
import io
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

ROOT = Path(__file__).resolve().parent.parent
spec = importlib.util.spec_from_file_location("release_audit", ROOT / "scripts/release-audit.py")
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)


def audit(**overrides):
    settings = dict(max_report_bytes=2097152, max_command_bytes=32768,
                    max_text_file_bytes=131072, max_native_files=256, command_seconds=5, platform="linux",
                    max_metadata_bytes=8388608, max_cargo_packages=1024)
    settings.update(overrides)
    return module.Audit(argparse.Namespace(**settings))


def synthetic_cargo_notice_record(graph, platform):
    """Synthetic records exercise pinned upstream files and narrow public-dedication cases."""
    policy = json.loads((ROOT / "scripts/release-policy.json").read_text(encoding="utf-8"))
    assets = json.loads((ROOT / "packaging/third-party-notices/assets.json").read_text(encoding="utf-8"))["assets"]
    crate_policy = json.loads((ROOT / "packaging/third-party-notices/crates.json").read_text(encoding="utf-8"))
    configured = {row["package"] + "@" + row["version"]: row for row in crate_policy["clarifications"]
                  if graph["target"] in row["targets"]}
    public = {row["package"] + "@" + row["version"]: row for row in crate_policy["public_dedications"]
              if graph["target"] in row["targets"]}
    packages, licenses, clarifications, public_dedications = [], [], [], []
    for source in graph["packages"]:
        if source.get("source_kind") != "registry-or-git" or "runtime" not in source.get("contexts", []):
            continue
        key = source["name"] + "@" + source["version"]
        resolved = configured.get(key)
        dedication = public.get(key)
        if resolved:
            license_ids = [resolved["license_id"]]
            digest = resolved["sha256"]
            source_kind = "upstream-git"
            source_digest = digest
            clarifications.append(dict(
                package_id=source["id"], name=source["name"], version=source["version"],
                declared_expression=resolved["declared_expression"], license_id=resolved["license_id"],
                repository=resolved["repository"], package_commit=resolved["package_commit"],
                registry_checksum=resolved["registry_checksum"], source_commit=resolved["source_commit"],
                file=resolved["file"], sha256=digest, source_note=resolved["source_note"],
            ))
            if inherited := resolved.get("inherited_sha256"):
                licenses.append(dict(id=resolved["license_id"], sha256=inherited, source_sha256=inherited,
                                     source_kind="package-file", package_ids=[source["id"]]))
        elif dedication:
            license_ids = [dedication["license_id"]]
            digest = hashlib.sha256((dedication["package"] + " canonical dedication").encode()).hexdigest()
            source_kind = "canonical-public-dedication"
            source_digest = digest
            public_dedications.append(dict(
                package_id=source["id"], name=source["name"], version=source["version"],
                declared_expression=dedication["declared_expression"], license_id=dedication["license_id"],
                repository=dedication["repository"], package_commit=dedication["package_commit"],
                registry_checksum=dedication["registry_checksum"],
            ))
        elif source["name"] == "openjpeg2-pure-rs":
            license_ids = ["BSD-2-Clause"]
            digest = hashlib.sha256(b"BSD-2-Clause package license text").hexdigest()
            source_kind = "package-file"
            source_digest = digest
        else:
            license_ids = ["MIT"]
            digest = hashlib.sha256(b"synthetic MIT source text").hexdigest()
            source_kind = "package-file"
            source_digest = digest
        raw_expression = source.get("license") or ""
        declared_expression = policy["legacy_cargo_license_aliases"].get(raw_expression, raw_expression)
        packages.append(dict(id=source["id"], name=source["name"], version=source["version"],
                             declared_license=declared_expression, license_ids=license_ids))
        licenses.append(dict(id=license_ids[0], sha256=digest, source_sha256=source_digest,
                             source_kind=source_kind, package_ids=[source["id"]]))
    merged_licenses = {}
    for row in licenses:
        key = (row["id"], row["sha256"])
        if key not in merged_licenses:
            merged_licenses[key] = dict(row, package_ids=list(row["package_ids"]))
        else:
            merged_licenses[key]["package_ids"].extend(row["package_ids"])
    licenses = [dict(row, package_ids=sorted(set(row["package_ids"])))
                for row in merged_licenses.values()]
    return dict(
        kind="cargo-notices", manifest_schema=1, target=graph["target"], packages=packages,
        license_texts=licenses, package_notices=[], clarifications=clarifications,
        public_dedications=public_dedications,
        manual_assets=[dict(name=row["name"], file=row["file"], sha256=row["sha256"]) for row in assets],
        artifact=dict(path="dist/" + platform + "/" + policy["required_notice_paths"][platform],
                      sha256="e" * 64, bytes=123), manifest_sha256="f" * 64)

class Reports(unittest.TestCase):
    def test_exact_bytes_bounds_missing_and_private_paths(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "Iris"
            path.write_bytes(b"actual staged binary")
            report = audit(max_command_bytes=16, max_text_file_bytes=8, max_report_bytes=8192)
            with patch.dict(os.environ, {"GITHUB_WORKSPACE": directory}):
                report.file(path, text=True)
                report.file(path.parent / "absent")
            record = report.records[0]
            self.assertEqual(record["sha256"], hashlib.sha256(path.read_bytes()).hexdigest())
            self.assertEqual(record["path"], "$WORKSPACE/Iris")
            self.assertTrue(record["truncated"])
            self.assertEqual(report.records[1]["kind"], "missing")
            report.command(sys.executable, "-c", "print('x'*100)")
            self.assertTrue(report.records[-1]["truncated"])
            self.assertEqual(report.records[-1]["text"], "x" * 16)
            report.command("iris-nonexistent-inspector")
            self.assertEqual(report.records[-1]["status"], "FileNotFoundError")
            for _ in range(100):
                report.add("evidence", text="x" * 512)
            self.assertGreater(report.omitted, 0)
            self.assertLess(len(json.dumps(report.records).encode()), 8192)

    def test_cargo_notices_bind_to_the_staged_user_readable_file(self):
        policy = json.loads((ROOT / "scripts/release-policy.json").read_text(encoding="utf-8"))
        relative = policy["required_notice_paths"]["linux"]
        with tempfile.TemporaryDirectory() as directory:
            previous = Path.cwd()
            try:
                os.chdir(directory)
                artifact = Path("dist/linux") / relative
                artifact.parent.mkdir(parents=True)
                content = b"synthetic target-specific notices\n"
                artifact.write_bytes(content)
                manifest = {
                    "schema": 1,
                    "target": "x86_64-unknown-linux-gnu",
                    "artifact_path": relative,
                    "artifact_sha256": hashlib.sha256(content).hexdigest(),
                    "artifact_bytes": len(content),
                    "packages": [],
                    "license_texts": [],
                    "package_notices": [],
                    "manual_assets": [],
                    "clarifications": [],
                }
                manifest_path = Path(directory) / "notice-evidence.json"
                manifest_path.write_text(json.dumps(manifest), encoding="utf-8")
                report = audit(platform="linux")
                self.assertTrue(report.cargo_notices(manifest_path, Path("dist/linux")))
                record = report.records[0]
                self.assertEqual(record["kind"], "cargo-notices")
                self.assertEqual(record["artifact"]["path"], "dist/linux/" + relative)
                self.assertEqual(record["artifact"]["sha256"], hashlib.sha256(content).hexdigest())
                artifact.write_bytes(b"tampered\n")
                failed = audit(platform="linux")
                self.assertFalse(failed.cargo_notices(manifest_path, Path("dist/linux")))
                self.assertEqual(failed.records[0]["kind"], "missing")
            finally:
                os.chdir(previous)

    def test_required_cargo_notice_cli_fails_without_manifest(self):
        with tempfile.TemporaryDirectory() as directory:
            result = subprocess.run([
                sys.executable, str(ROOT / "scripts/release-audit.py"), "linux",
                "--output", str(Path(directory) / "report.json"), "--require-cargo-notices",
            ], capture_output=True, text=True, check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("cargo notice manifest required but not supplied", result.stderr)

    def test_json_escaped_windows_paths_keep_exact_probe_binding(self):
        workspace = r"D:\a\iris\iris"
        home = "C:\\Users\\privat\u00e9"
        suffix = r"\dist\windows\Iris\avcodec-62.dll"
        path = workspace + suffix
        expected = "$WORKSPACE" + suffix
        with patch.dict(os.environ, GITHUB_WORKSPACE=workspace, USERPROFILE=home):
            report = audit()
            self.assertEqual(report.clean(path), expected)
            self.assertEqual(report.clean(home + r"\binary"), r"$HOME\binary")
            report.add("file", path=path, bytes=12, sha256="a" * 64)
            for ascii_only in (True, False):
                with self.subTest(ensure_ascii=ascii_only):
                    raw = json.dumps(dict(library=path, home=home + r"\binary"), ensure_ascii=ascii_only)
                    report.add("command", argv=["python", "release-audit.py", "probe-library", path],
                               status=0, text=raw, truncated=False)
                    probe = report.records[-1]
                    self.assertEqual(probe["argv"][3], expected)
                    self.assertEqual(probe["argv"][3], report.records[0]["path"])
                    self.assertEqual(json.loads(probe["text"]), dict(library=expected, home=r"$HOME\binary"))
                    for root in (workspace, home):
                        self.assertNotIn(root, probe["text"])
                        self.assertNotIn(json.dumps(root, ensure_ascii=ascii_only)[1:-1], probe["text"])

    def test_text_file_capture_uses_its_own_byte_limit(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "copyright"
            report = audit()
            for size, truncated in ((69004, False), (131072, False), (131073, True)):
                with self.subTest(bytes=size):
                    raw = b"x" * size
                    path.write_bytes(raw)
                    report.file(path, text=True)
                    record = report.records[-1]
                    self.assertEqual(record["bytes"], size)
                    self.assertEqual(record["sha256"], hashlib.sha256(raw).hexdigest())
                    self.assertEqual(record["text"], raw[:131072].decode())
                    self.assertIs(record["truncated"], truncated)

    def test_cargo_root_target_features_and_dependency_contexts(self):
        def metadata(minimal):
            # Metadata catalog; resolve features intentionally overstate the product
            # (workspace-wide unification) to prove the graph uses tree features.
            names = ["iris-ui-shell", "common", "common-child", "video", "build-tool", "macro", "helper",
                     "git-dep", "dev-only", "unrelated-workspace", "other-target"]
            packages = [dict(id=name, name=name, version="1.2.3",
                             source=(None if name == "iris-ui-shell" else
                                     "git+https://example.invalid/dependency#abc" if name == "git-dep" else
                                     "registry+https://example.invalid/index"),
                             manifest_path=str(ROOT / "crates/ui-shell/Cargo.toml") if name == "iris-ui-shell" else f"/cache/{name}/Cargo.toml",
                             license=None if name == "iris-ui-shell" else "MIT OR Apache-2.0",
                             license_file=None if name != "common" else "/cache/common/LICENSE",
                             targets=[dict(kind=["proc-macro" if name == "macro" else "lib"])])
                        for name in names]
            def dep(name, kind=None):
                return dict(pkg=name, name=name.replace("-", "_"),
                            dep_kinds=[dict(kind=kind, target=None)])
            # Metadata can retain inactive target declarations for the same package edge.
            common = dict(pkg="common", name="common", dep_kinds=[
                dict(kind=None, target=None),
                dict(kind=None, target='cfg(target_family = "wasm")'),
                dict(kind="build", target=None),
                dict(kind="build", target="cfg(windows)"),
            ])
            root_deps = [common, dep("macro"), dep("git-dep"), dep("dev-only", "dev"),
                         dict(pkg="other-target", name="other",
                              dep_kinds=[dict(kind=None, target='cfg(target_arch = "wasm32")')])]
            root_deps.append(dep("build-tool", "build"))
            if not minimal:
                root_deps.append(dep("video"))
            nodes = [dict(id=name, features=(["minimal", "leaked"] if minimal else ["default", "video", "leaked"])
                          if name == "iris-ui-shell" else ["leaked"] if name in ("common", "video") else [],
                          deps=root_deps if name == "iris-ui-shell" else
                          [dep("common-child")] if name == "common" else
                          [dep("helper")] if name in ("macro", "build-tool") else [])
                     for name in names]
            return dict(packages=packages, resolve=dict(root=None, nodes=nodes),
                        workspace_members=["iris-ui-shell", "unrelated-workspace"])

        def tree_text(minimal):
            lines = ["iris-ui-shell v1.2.3 (/workspace/crates/ui-shell)|" + ("minimal" if minimal else "default,video"),
                     "|-- common v1.2.3|runtime",
                     "|   `-- common-child v1.2.3|runtime-child",
                     "|-- macro v1.2.3 (proc-macro)|",
                     "|   `-- helper v1.2.3|",
                     "|-- git-dep v1.2.3 (https://example.invalid/dependency#abc)|",
                     "[build-dependencies]",
                     "|-- common v1.2.3|host",
                     "|   `-- common-child v1.2.3|host-child",
                     "`-- build-tool v1.2.3|",
                     "    `-- helper v1.2.3| (*)"]
            if not minimal:
                lines.insert(1, "|-- video v1.2.3|")
            return "\n".join(lines) + "\n"

        for platform, host in (("linux", "x86_64-unknown-linux-gnu"),
                               ("macos", "aarch64-apple-darwin"),
                               ("windows", "x86_64-pc-windows-msvc")):
            with self.subTest(platform=platform):
                report = audit(platform=platform)
                minimal = False
                with patch.dict(os.environ, CARGO_TERM_COLOR="always"), \
                     patch.object(report, "cargo_metadata", return_value=metadata(minimal)) as meta_cmd, \
                     patch.object(report, "cargo_tree", return_value=tree_text(minimal)) as tree_cmd:
                    report.cargo_graph(f"rustc version\nhost: {host}\n")
                meta_argv = meta_cmd.call_args.args[0]
                expected_meta = ["cargo", "metadata", "--format-version", "1", "--locked", "--offline",
                            "--filter-platform", host, "--manifest-path", "crates/ui-shell/Cargo.toml"]
                self.assertEqual(meta_argv, expected_meta + (["--no-default-features", "--features", "minimal"] if minimal else []))
                tree_argv = tree_cmd.call_args.args[0]
                expected_tree = ["cargo", "tree", "--color", "never", "-p", "iris-ui-shell", "--target", host,
                                 "--offline", "--locked", "--prefix", "indent", "--charset", "ascii",
                                 "--format", "{p}|{f}", "-e", "normal,build"]
                self.assertEqual(tree_argv, expected_tree + (["--no-default-features", "--features", "minimal"] if minimal else []))
                graph = report.records[-1]
                self.assertEqual(graph["status"], "captured")
                self.assertEqual(graph["root"], "iris-ui-shell")
                selected = {p["id"]: p for p in graph["packages"]}
                self.assertEqual(set(selected), {"iris-ui-shell", "common", "common-child", "build-tool", "macro", "helper", "git-dep"}
                                 | (set() if minimal else {"video"}))
                # Tree features win; workspace-wide leaked features are absent.
                self.assertEqual(selected["iris-ui-shell"]["features"], ["minimal"] if minimal else ["default", "video"])
                self.assertEqual(selected["common"]["features"], ["host", "runtime"])
                self.assertEqual(selected["common-child"]["features"], ["host-child", "runtime-child"])
                for pkg in selected.values():
                    self.assertNotIn("leaked", pkg["features"])
                self.assertEqual(selected["macro"]["contexts"], ["proc-macro"])
                self.assertEqual(selected["helper"]["contexts"], ["build"])
                self.assertEqual(selected["build-tool"]["contexts"], ["build"])
                self.assertEqual(selected["common"]["contexts"], ["build", "runtime"])
                self.assertEqual(selected["common-child"]["contexts"], ["build", "runtime"])
                self.assertEqual(selected["git-dep"]["source"], "git+https://example.invalid/dependency#abc")
                self.assertEqual(selected["common"]["license"], "MIT OR Apache-2.0")
                self.assertEqual(selected["common"]["license_file"], "/cache/common/LICENSE")
                self.assertEqual(selected["iris-ui-shell"]["missing_metadata"], ["license", "license_file"])
                self.assertIsNone(selected["iris-ui-shell"]["source"])
                self.assertTrue(any(e["dependency_kind"] == "build" for e in graph["edges"]))
                self.assertTrue(any(e["proc_macro"] for e in graph["edges"]))
                common_edges = [e for e in graph["edges"] if e["destination"] == "common"]
                self.assertEqual(len(common_edges), 1)
                self.assertEqual(common_edges[0]["dependency_kind"], "ambiguous")
                self.assertEqual(common_edges[0]["dependency_kinds"], ["build", "normal"])
                self.assertNotIn("target", common_edges[0])
                self.assertTrue(all(e["source"] in selected and e["destination"] in selected for e in graph["edges"]))
                # Dev-only, unrelated workspace and other-target nodes never enter the product closure.
                self.assertNotIn("dev-only", selected)
                self.assertNotIn("unrelated-workspace", selected)
                self.assertNotIn("other-target", selected)

        report = audit(max_cargo_packages=2)
        with patch.object(report, "cargo_metadata", return_value=metadata(False)), \
             patch.object(report, "cargo_tree", return_value=tree_text(False)):
            report.cargo_graph("host: test-host\n")
        graph = report.records[-1]
        self.assertEqual(graph["status"], "partial")
        self.assertTrue(graph["truncated"])
        self.assertEqual(len(graph["packages"]), 2)
        self.assertTrue(all(e["destination"] in {p["id"] for p in graph["packages"]} for e in graph["edges"]))
        report = audit(max_report_bytes=1024)
        with patch.object(report, "cargo_metadata", return_value=metadata(False)), \
             patch.object(report, "cargo_tree", return_value=tree_text(False)):
            report.cargo_graph("host: test-host\n")
        self.assertEqual(report.records[-1]["status"], "absent")
        self.assertTrue(report.records[-1]["truncated"])
        self.assertIn("report byte budget", report.records[-1]["reason"])
        for rustc, response in (("", metadata(False)), ("host: test-host\n", {})):
            report = audit()
            with patch.object(report, "cargo_metadata", return_value=response), \
                 patch.object(report, "cargo_tree", return_value=tree_text(False)):
                report.cargo_graph(rustc)
            self.assertEqual(report.records[-1]["status"], "absent")

    def test_metadata_miss_retains_partial_product_tree(self):
        for platform, host in (("macos", "aarch64-apple-darwin"),
                               ("windows", "x86_64-pc-windows-msvc")):
            minimal = False
            tree = ("iris-ui-shell v0.4.0 (/workspace/crates/ui-shell)|" +
                    ("minimal" if minimal else "default,video,pdf") + "\n" +
                    ("" if minimal else "|-- video v1.2.3|decode\n") +
                    "|-- common v1.2.3|std\n"
                    "|-- macro v1.2.3 (proc-macro)|derive\n"
                    "|   `-- helper v1.2.3|\n"
                    "|-- git-dep v1.2.3 (https://example.invalid/repo#abc)|feature\n"
                    "[build-dependencies]\n"
                    "|-- common v1.2.3|std (*)\n"
                    "`-- build-tool v1.2.3|\n"
                    "    `-- helper v1.2.3| (*)\n")
            with self.subTest(platform=platform):
                report = audit(platform=platform)
                with patch.object(report, "cargo_metadata", side_effect=ValueError("aligned v0.4.3 not cached")) as meta, \
                     patch.object(report, "cargo_tree", return_value=tree) as cmd:
                    report.cargo_graph(f"host: {host}\n")
                for argv in (meta.call_args.args[0], cmd.call_args.args[0]):
                    self.assertIn("--locked", argv)
                    self.assertIn("--offline", argv)
                    self.assertIn(host, argv)
                    self.assertEqual("--no-default-features" in argv, minimal)
                    self.assertEqual("minimal" in argv, minimal)
                self.assertEqual(cmd.call_count, 1)  # no network retry
                graph = report.records[-1]
                self.assertEqual(graph["status"], "partial")
                self.assertFalse(graph["truncated"])
                self.assertIn("aligned", graph["metadata_error"])
                self.assertEqual(graph["variant"], "minimal" if minimal else "product")
                packages = {p["name"]: p for p in graph["packages"]}
                self.assertEqual(set(packages), {"iris-ui-shell", "common", "macro", "helper",
                                                "git-dep", "build-tool"} | (set() if minimal else {"video"}))
                root = packages["iris-ui-shell"]
                self.assertEqual(graph["root"], root["id"])
                self.assertEqual(root["tree_identity"], report.clean("iris-ui-shell v0.4.0 (/workspace/crates/ui-shell)"))
                self.assertEqual(root["features"], ["minimal"] if minimal else ["default", "pdf", "video"])
                self.assertEqual(root["source_kind"], "path")
                self.assertEqual(root["source"], report.clean("/workspace/crates/ui-shell"))
                self.assertEqual(packages["git-dep"]["source"], "https://example.invalid/repo#abc")
                self.assertEqual(packages["git-dep"]["source_kind"], "tree-location")
                self.assertIsNone(packages["common"]["source"])
                self.assertEqual(packages["common"]["source_kind"], "unavailable")
                self.assertIn("source", packages["common"]["missing_metadata"])
                self.assertEqual(packages["common"]["features"], ["std"])
                self.assertEqual(packages["common"]["contexts"], ["build", "runtime"])
                self.assertEqual(packages["macro"]["contexts"], ["proc-macro"])
                self.assertEqual(packages["helper"]["contexts"], ["build"])
                for package in packages.values():
                    self.assertEqual(package["status"], "partial")
                    self.assertEqual(package["version"], "0.4.0" if package is root else "1.2.3")
                    for field in ("license", "license_file"):
                        self.assertIsNone(package[field])
                        self.assertIn(field, package["missing_metadata"])
                edges = {e["destination"]: e for e in graph["edges"] if e["source"] == root["id"]}
                self.assertEqual(edges[packages["common"]["id"]]["dependency_kinds"], ["build", "normal"])
                self.assertTrue(edges[packages["macro"]["id"]]["proc_macro"])
                self.assertEqual(edges[packages["build-tool"]["id"]]["dependency_kind"], "build")

                bounded = audit(platform=platform, max_cargo_packages=2)
                with patch.object(bounded, "cargo_metadata", side_effect=ValueError("offline miss")), \
                     patch.object(bounded, "cargo_tree", return_value=tree):
                    bounded.cargo_graph(f"host: {host}\n")
                limited = bounded.records[-1]
                self.assertEqual(limited["status"], "partial")
                self.assertTrue(limited["truncated"])
                self.assertEqual(len(limited["packages"]), 2)
                ids = {p["id"] for p in limited["packages"]}
                self.assertTrue(all(e["source"] in ids and e["destination"] in ids for e in limited["edges"]))

    def test_metadata_miss_does_not_hide_tree_failure_or_ambiguous_identity(self):
        root = "iris-ui-shell v0.4.0 (/workspace/crates/ui-shell)|default\n"
        for tree in (ValueError("tree offline miss"), "", root + "`-- dep unknown identity|\n",
                     root + "|-- dep v1.0.0 (proc-macro)|\n`-- dep v1.0.0|\n"):
            with self.subTest(tree=tree):
                report = audit()
                with patch.object(report, "cargo_metadata", side_effect=ValueError("offline miss")), \
                     patch.object(report, "cargo_tree", **({"side_effect": tree} if isinstance(tree, Exception)
                                                          else {"return_value": tree})) as cmd:
                    report.cargo_graph("host: test-host\n")
                self.assertEqual(cmd.call_count, 1)
                graph = report.records[-1]
                self.assertEqual(graph["status"], "absent")
                self.assertEqual(graph["packages"], [])
                self.assertEqual(graph["edges"], [])

    def test_ambiguous_catalog_does_not_fall_back_to_tree_ids(self):
        packages = [dict(id="root", name="iris-ui-shell", version="0.4.0", source=None)]
        packages.extend(dict(id=identity, name="dep", version="1.0.0", source=identity)
                        for identity in ("registry+one", "registry+two"))
        report = audit()
        with patch.object(report, "cargo_metadata", return_value=dict(packages=packages)), \
             patch.object(report, "cargo_tree", return_value=(
                 "iris-ui-shell v0.4.0 (/workspace/crates/ui-shell)|default\n`-- dep v1.0.0|\n")):
            report.cargo_graph("host: test-host\n")
        self.assertEqual(report.records[-1]["status"], "absent")
        self.assertIn("ambiguous catalog", report.records[-1]["reason"])
        self.assertEqual(report.records[-1]["packages"], [])

    def test_tree_features_win_over_workspace_wide_metadata_leak(self):
        # Exact shortfall from the checkout: metadata unifies image/avif,
        # tokio/test-util and iris-thumb-preview/test-fixtures from dev/bench
        # members, while the product tree has none of them.
        packages = [
            dict(id="iris-ui-shell", name="iris-ui-shell", version="0.4.0", source=None,
                 manifest_path=str(ROOT / "crates/ui-shell/Cargo.toml"), license=None, license_file=None,
                 targets=[dict(kind=["lib"])]),
            dict(id="image", name="image", version="0.25.10", source="registry+https://example.invalid/index",
                 manifest_path="/cache/image/Cargo.toml", license="MIT OR Apache-2.0", license_file=None,
                 targets=[dict(kind=["lib"])]),
            dict(id="tokio", name="tokio", version="1.54.1", source="registry+https://example.invalid/index",
                 manifest_path="/cache/tokio/Cargo.toml", license="MIT", license_file=None,
                 targets=[dict(kind=["lib"])]),
            dict(id="iris-thumb-preview", name="iris-thumb-preview", version="0.4.0", source=None,
                 manifest_path=str(ROOT / "crates/thumb-preview/Cargo.toml"), license=None, license_file=None,
                 targets=[dict(kind=["lib"])]),
        ]
        def dep(name):
            return dict(pkg=name, name=name.replace("-", "_"), dep_kinds=[dict(kind=None, target=None)])
        nodes = [
            dict(id="iris-ui-shell", features=["default", "video", "leaked"],
                 deps=[dep("image"), dep("tokio"), dep("iris-thumb-preview")]),
            dict(id="image", features=["avif", "bmp", "gif"], deps=[]),
            dict(id="tokio", features=["test-util", "rt"], deps=[]),
            dict(id="iris-thumb-preview", features=["test-fixtures", "video"], deps=[]),
        ]
        leaked = dict(packages=packages, resolve=dict(root=None, nodes=nodes), workspace_members=["iris-ui-shell"])
        tree = ("iris-ui-shell v0.4.0 (/workspace/crates/ui-shell)|default,video\n"
                "|-- image v0.25.10|bmp,gif\n"
                "|-- tokio v1.54.1|rt\n"
                "`-- iris-thumb-preview v0.4.0 (/workspace/crates/thumb-preview)|video\n")
        report = audit(platform="linux")
        with patch.object(report, "cargo_metadata", return_value=leaked), \
             patch.object(report, "cargo_tree", return_value=tree):
            report.cargo_graph("host: x86_64-unknown-linux-gnu\n")
        graph = report.records[-1]
        self.assertEqual(graph["status"], "captured")
        selected = {p["id"]: p for p in graph["packages"]}
        self.assertEqual(set(selected), {"iris-ui-shell", "image", "tokio", "iris-thumb-preview"})
        self.assertEqual(selected["image"]["features"], ["bmp", "gif"])
        self.assertNotIn("avif", selected["image"]["features"])
        self.assertEqual(selected["tokio"]["features"], ["rt"])
        self.assertNotIn("test-util", selected["tokio"]["features"])
        self.assertEqual(selected["iris-thumb-preview"]["features"], ["video"])
        self.assertNotIn("test-fixtures", selected["iris-thumb-preview"]["features"])
        self.assertEqual(selected["iris-ui-shell"]["features"], ["default", "video"])

    def test_workspace_home_paths_are_normalized_without_actions_env(self):
        # Outside GitHub Actions GITHUB_WORKSPACE/RUNNER_TEMP are absent, but
        # HOME is still set. The report must still hide the local workspace.
        workspace = str(Path(__file__).resolve().parent.parent)
        home = os.environ.get("HOME") or str(Path.home())
        with patch.dict(os.environ, clear=False):
            os.environ.pop("GITHUB_WORKSPACE", None)
            os.environ.pop("RUNNER_TEMP", None)
            self.assertNotIn("GITHUB_WORKSPACE", os.environ)
            report = audit()
            report.add("evidence", path=workspace + "/crates/ui-shell/Cargo.toml",
                       home_path=home + "/.cargo/registry/cache",
                       package_id="path+file://" + workspace + "/crates/ui-shell#iris-ui-shell@0.4.0")
            dumped = json.dumps(report.records)
            self.assertNotIn(workspace, dumped)
            if home and home != "/":
                self.assertNotIn(home, dumped)
            self.assertIn("$WORKSPACE", dumped)
            self.assertIn("$HOME", dumped)
        win_workspace = r"C:\Users\runner\work\iris\iris"
        with patch.dict(os.environ, {"GITHUB_WORKSPACE": win_workspace}, clear=False):
            report = audit()
            report.add("evidence", package_id="path+file:///C:/Users/runner/work/iris/iris/crates/ui-shell#iris-ui-shell@0.4.0")
            self.assertNotIn("runner", json.dumps(report.records))

    def test_metadata_bytes_failure_and_timeout_are_not_partial_json(self):
        report = audit(max_metadata_bytes=128, command_seconds=1)
        self.assertEqual(report.cargo_metadata([sys.executable, "-c", "print('{}')"]), {})
        for script in ("print('x'*129)", "import sys; sys.stderr.write('x'*129)",
                       "print('{}'); raise SystemExit(1)", "print('not-json')",
                       "import time; time.sleep(2)"):
            with self.subTest(script=script), self.assertRaises(ValueError):
                report.cargo_metadata([sys.executable, "-c", script])
        with self.assertRaises(ValueError):
            report.cargo_metadata(["iris-nonexistent-cargo"])
        commands = [r for r in report.records if r["kind"] == "cargo-metadata-command"]
        self.assertTrue(any(r["truncated"] for r in commands))
        self.assertTrue(any(r["status"] == "TimeoutExpired" for r in commands))
        self.assertTrue(all(r["stdout_bytes"] <= 128 for r in commands))

    def test_linux_closure_package_and_exact_ffmpeg_probe(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory) / "Iris"
            library = Path(directory) / "libavcodec.so.99"
            root.write_bytes(b"exe")
            library.write_bytes(b"native")
            report = audit()
            calls = []

            def command(*argv):
                calls.append(argv)
                if argv[0] == "ldd":
                    return f"libavcodec.so.99 => {library} (0x123)\nlibmissing.so => not found\n"
                if argv[:2] == ("dpkg-query", "-S"):
                    return f"libavcodec99:amd64: {library}\n" if argv[-1] == str(library) else ""
                return ""

            with patch.object(report, "command", side_effect=command):
                report.linux([root])
            files = [r for r in report.records if r["kind"] == "file"]
            self.assertTrue({str(root), str(library)}.issubset({r["path"] for r in files}))
            self.assertTrue(any(c[:2] == ("readelf", "-d") and c[-1] == str(library) for c in calls))
            self.assertTrue(any("probe-library" in c and c[-1] == str(library) for c in calls))
            owner = next(r for r in report.records if r["kind"] == "system-dependency")
            self.assertEqual(owner, dict(kind="system-dependency", platform="linux", path=str(library),
                                         sha256=module.Audit.sha256_file(library),
                                         package="libavcodec99", owner="libavcodec99:amd64"))
            self.assertIn(("apt-cache", "policy", "libavcodec99:amd64"), calls)
            self.assertTrue(any(c[:2] == ("dpkg-query", "-W") and c[-1] == "libavcodec99:amd64" for c in calls))
            self.assertTrue(any(r.get("dependency") == "libmissing.so => not found" for r in report.records))
            self.assertFalse(any(Path(c[0]).name == "ffmpeg" for c in calls))
            limited = audit(max_native_files=1)
            with patch.object(limited, "command", side_effect=command):
                list(limited.closure([root], "linux"))
            self.assertTrue(any(r.get("reason") == "native closure scan limit reached" for r in limited.records))

    def test_linux_owner_requires_exact_dpkg_path_and_retains_usr_merge_binding(self):
        path = "/usr/lib/synthetic/libgcc_s.so.1"
        alias = path[4:]
        for replies, expected in (
            ({path: "libgcc-s1:amd64: " + path}, True),
            ({alias: "libgcc-s1:amd64: " + alias}, True),
            ({path: "libgcc-s1:amd64: " + path + ".other"}, False),
            ({path: "libgcc-s1:amd64: /other/libgcc_s.so.1"}, False),
            ({path: "diversion by libgcc-s1: " + path}, False),
            ({}, False),
        ):
            with self.subTest(replies=replies):
                report = audit()
                report.add("native-file", path=path, bytes=12, sha256="a" * 64)
                def command(*argv):
                    return replies.get(argv[-1], "") if argv[:2] == ("dpkg-query", "-S") else ""
                with patch.object(report, "closure", return_value=iter([Path(path)])), patch.object(
                        report, "command", side_effect=command), patch.object(report, "file") as file:
                    report.linux([Path(path)])
                owners = [r for r in report.records if r["kind"] == "system-dependency"]
                if expected:
                    self.assertEqual(owners, [dict(kind="system-dependency", platform="linux", path=path,
                                                  sha256="a" * 64, package="libgcc-s1", owner="libgcc-s1:amd64")])
                    file.assert_any_call(Path("/usr/share/doc/libgcc-s1/copyright"), text=True)
                else:
                    self.assertFalse(owners)
                    self.assertTrue(any(r["kind"] == "missing" and r.get("path") == path for r in report.records))

    def test_ffmpeg_probe_selects_each_exact_linked_library(self):
        report = audit()
        libraries = ("libavcodec.62.dylib", "libavformat.62.dylib", "libavdevice.62.dylib",
                     "libavfilter.11.dylib", "libavutil.60.dylib", "libswscale.9.dylib",
                     "libswresample.6.dylib", "libavcodec.so.60", "avcodec-62.dll",
                     "avformat-61.dll", "avutil-60.dll", "swscale-9.dll")
        with patch.object(report, "command") as command:
            for name in libraries:
                report.ffmpeg(Path(name))
            for name in ("ffmpeg.exe", "avcodec-62.dll.bak", "avcodec-62.exe", "libavcodec"):
                report.ffmpeg(Path(name))
        self.assertEqual(command.call_count, len(libraries))
        self.assertTrue(all(call.args[2] == "probe-library" for call in command.call_args_list))
        self.assertEqual([Path(call.args[3]).name for call in command.call_args_list], list(libraries))

    def test_macos_load_commands_and_ambiguous_brew_provenance(self):
        with tempfile.TemporaryDirectory() as directory:
            base = Path(directory)
            exe = base / "Iris.app/Contents/MacOS/Iris"
            lib = base / "Iris.app/Contents/Frameworks/libavcodec.99.dylib"
            for path in (exe, lib):
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(b"staged bytes")
            for formula in ("ffmpeg", "ffmpeg-other"):
                source = base / "Cellar" / formula / "1.0/lib" / lib.name
                source.parent.mkdir(parents=True)
                source.write_bytes(b"original pre-install-name/signing bytes")
            report = audit()
            calls = []

            def command(*argv):
                calls.append(argv)
                if argv[:2] == ("otool", "-L"):
                    if argv[-1] == str(exe):
                        return (f"{argv[-1]}:\n\t@executable_path/../Frameworks/{lib.name} (compatibility version 1.0)\n"
                                f"\t/System/Library/Frameworks/Foundation.framework/Versions/C/Foundation (compatibility version 1.0)\n")
                    return f"{lib}:\n\t@rpath/missing.dylib (compatibility version 1.0)\n"
                if argv == ("brew", "--cellar"):
                    return str(base / "Cellar")
                return ""

            with patch.object(report, "command", side_effect=command):
                report.macos([exe, lib])
            matches = [r for r in report.records if r["kind"] == "provenance-match"]
            self.assertEqual(matches[0]["status"], "ambiguous")
            self.assertEqual(len(matches[0]["candidates"]), 2)
            self.assertIn(("brew", "info", "--json=v2", "ffmpeg"), calls)
            self.assertTrue(any(r.get("dependency") == "@rpath/missing.dylib" for r in report.records))
            self.assertTrue(any(r["kind"] == "system-dependency" and "Foundation.framework" in r["resolved"] for r in report.records))
            self.assertFalse(any(call[:2] == ("otool", "-L") and "Foundation.framework" in call[-1] for call in calls))
            self.assertTrue(any("probe-library" in c and c[-1] == str(lib) for c in calls))

    def test_macos_absolute_homebrew_dependency_repeats_identical_file_observations(self):
        with tempfile.TemporaryDirectory() as directory:
            base = Path(directory).resolve()
            exe = base / "Iris.app/Contents/MacOS/Iris"
            cellar = base / "Cellar"
            keg = cellar / "ffmpeg/1.0"
            lib = keg / "lib/libavcodec.99.dylib"
            for path, content in ((exe, b"staged executable"), (lib, b"external Homebrew dylib"),
                                  (keg / "INSTALL_RECEIPT.json", b"{}"),
                                  (keg / ".brew/ffmpeg.rb", b"# synthetic formula")):
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(content)
            report = audit(platform="macos")

            def command(*argv):
                if argv[:2] == ("otool", "-L"):
                    dependency = f"\t{lib} (compatibility version 1.0)\n" if argv[-1] == str(exe) else ""
                    return f"{argv[-1]}:\n{dependency}"
                if argv == ("brew", "--cellar"):
                    return str(cellar)
                return ""

            with patch.object(report, "command", side_effect=command):
                report.macos([exe])
            path = report.clean(str(lib))
            observations = [r for r in report.records if r["kind"] == "file" and r["path"] == path]
            self.assertEqual(len(observations), 2)  # Native closure, then Homebrew candidate.
            self.assertEqual(observations[0], observations[1])
            self.assertEqual(observations[0]["sha256"], hashlib.sha256(lib.read_bytes()).hexdigest())
            self.assertEqual(observations[0]["bytes"], len(lib.read_bytes()))
            self.assertEqual(len([r for r in report.records
                                  if r["kind"] == "native-file" and r["path"] == path]), 1)
            provenance = next(r for r in report.records if r["kind"] == "homebrew")
            self.assertEqual((provenance["staged"], provenance["candidate"]), (path, path))
            match = next(r for r in report.records if r["kind"] == "provenance-match")
            self.assertEqual(match["candidates"], [path])
            self.assertEqual(match["status"], "candidate only")
            self.assertFalse(any(r["kind"] == "missing" for r in report.records))

    def test_windows_product_and_import_inspector(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "Iris.exe"
            path.write_bytes(b"actual portable executable")
            dlls = [Path(directory) / name for name in ("avcodec-62.dll", "avformat-61.dll", "pdfium.dll")]
            for dll in dlls:
                dll.write_bytes(b"staged native bytes")
            report = audit()
            with patch.object(module.shutil, "which", return_value="llvm-readobj"), patch.object(report, "command") as command:
                report.windows(path)
            command.assert_any_call("llvm-readobj", "--coff-imports", str(path))
            self.assertEqual(len([call for call in command.call_args_list
                                  if call.args[:2] == ("llvm-readobj", "--coff-imports")]), 1)
            probes = [call for call in command.call_args_list if "probe-library" in call.args]
            self.assertEqual([call.args[3] for call in probes], [str(dll) for dll in dlls[:2]])
            self.assertTrue(all(call.args[0] == sys.executable
                                and Path(call.args[1]).name == "release-audit.py" for call in probes))
            self.assertFalse(any(Path(call.args[0]).name == "ffmpeg" for call in command.call_args_list))
            self.assertTrue(any(row["kind"] == "file" and row["path"] == str(dll) for dll in dlls
                                for row in report.records))
            build = next(r for r in report.records if r["kind"] == "build")
            self.assertEqual(build["variant"], "product")
            self.assertEqual(build["features"], "Cargo defaults")
            self.assertNotIn("cargo_flags", build)
            self.assertIn("verified exact-SHA product stage", build["native_preview"])
            report = audit()
            with patch.object(module.shutil, "which", return_value=None), patch.object(report, "command", return_value=""):
                report.windows(path)
            self.assertTrue(any(r["kind"] == "missing" for r in report.records))

    def test_product_build_records_follow_the_shared_profile(self):
        levels = {"linux": "z", "macos": "3", "windows": "3"}
        for platform, level in levels.items():
            with self.subTest(platform=platform):
                report = audit(platform=platform)
                report.product_build(platform)
                build = report.records[-1]
                self.assertEqual(build["kind"], "build")
                self.assertEqual(build["variant"], "product")
                self.assertEqual(build["features"], "Cargo defaults")
                self.assertEqual(build["build_profile"], "release")
                self.assertEqual(build["opt_level"], level)

        changed = json.loads(module.PRODUCT_PROFILE.read_text(encoding="utf-8"))
        changed["platforms"]["linux"]["release_opt_level"] = "3"
        changed["platforms"]["macos"]["release_opt_level"] = "2"
        with tempfile.TemporaryDirectory(prefix="iris-release-profile-") as directory:
            profile = Path(directory) / "product-build-profile.json"
            profile.write_text(json.dumps(changed), encoding="utf-8")
            with patch.object(module, "PRODUCT_PROFILE", profile):
                report = audit(platform="linux")
                report.product_build("linux")
                self.assertEqual(report.records[-1]["opt_level"], "3")
                report = audit(platform="macos")
                report.product_build("macos")
                self.assertEqual(report.records[-1]["opt_level"], "2")

    def test_product_build_dispatch_sites_bind_each_platform(self):
        source = (ROOT / "scripts/release-audit.py").read_text(encoding="utf-8")
        main = source.split("def main():", 1)[1]
        linux = main.split('if args.platform == "linux":', 1)[1].split(
            'elif args.platform == "macos":', 1)[0]
        macos = main.split('elif args.platform == "macos":', 1)[1].split("else:", 1)[0]
        windows = "audit.windows(" + main.split('    else:\n        audit.windows(', 1)[1]
        self.assertRegex(linux, r'audit\.product_build\(\s*"linux"\s*\)')
        self.assertRegex(macos, r'audit\.product_build\(\s*"macos"\s*\)')
        self.assertRegex(windows, r'audit\.windows\(')

    def test_pdfium_pins_match_fetch_policy(self):
        fetch = (ROOT / "scripts/fetch-pdfium-runtime.sh").read_text()
        def pin(name):
            return re.search(r"^" + name + r'="?([^"\n]+)"?$', fetch, re.M)[1]
        policy = module.PDFIUM_ATTESTATION
        self.assertEqual(pin("pdfium_commit"), module.PDFIUM_COMMIT)
        self.assertEqual(policy["signer_digest"], module.PDFIUM_COMMIT)
        self.assertEqual(policy["source_digest"], module.PDFIUM_COMMIT)
        for key, name in (("pin_sha256", "attestation_sha256"),
                          ("bundle_bytes", "attestation_bytes"), ("repo", "repo"),
                          ("signer_workflow", "signer_workflow"), ("source_ref", "source_ref")):
            self.assertEqual(pin("pdfium_" + name), str(policy[key]))
        archives = re.findall(r'asset="([^"]+)"\s+asset_bytes=(\d+)\s+asset_sha256="([^"]+)"', fetch)
        self.assertEqual({name: (int(size), digest) for name, size, digest in archives},
                         module.PDFIUM_ARCHIVES)

    def test_pdfium_attestation_requires_matching_staged_provenance(self):
        with tempfile.TemporaryDirectory() as directory:
            docs = Path(directory) / "usr/share/doc/iris/pdfium"
            library = Path(directory) / "usr/lib/iris/libpdfium.so"
            docs.mkdir(parents=True)
            library.parent.mkdir(parents=True)
            library.write_bytes(b"staged PDFium bytes")
            library_sha256 = hashlib.sha256(library.read_bytes()).hexdigest()
            policy = module.PDFIUM_ATTESTATION
            record = {
                "schema": 2,
                "runtime": {"path": "usr/lib/iris/libpdfium.so", "sha256": library_sha256},
                "attestation": dict(policy, status="verified", bundle_sha256=policy["pin_sha256"],
                                    verifier_version="2.83.0", verifier_sha256="a" * 64),
            }
            provenance = docs / "PROVENANCE.json"
            report = audit(max_command_bytes=4096)
            def check(value):
                provenance.write_text(json.dumps(value), encoding="utf-8")
                return report.pdfium_attestation(docs, library)
            def rejected(value):
                result = check(value)
                self.assertFalse(result["attestation_verified"])
                self.assertEqual(result["attestation_status"], "unknown")

            for asset, (size, digest) in module.PDFIUM_ARCHIVES.items():
                record["archive"] = dict(asset=asset, bytes=size, sha256=digest)
                record["attestation"]["subject_sha256"] = digest
                with self.subTest(asset=asset):
                    verified = check(record)
                    self.assertTrue(verified["attestation_verified"])
                    self.assertEqual(verified["asset_sha256"], digest)
                    self.assertEqual(verified["library_sha256"], library_sha256)
                    self.assertEqual(verified["attestation_pin_sha256"], policy["pin_sha256"])
                    self.assertEqual(verified["verifier_version"], "2.83.0")
                    self.assertEqual(verified["verifier_sha256"], "a" * 64)
                    self.assertIn("not TUF-root or legal approval", verified["note"])

            old_schema = copy.deepcopy(record)
            old_schema["schema"] = 1
            rejected(old_schema)

            # Every required attestation field must be present and exact, including
            # plausible but unpinned digests, signer workflow/ref, and archive subject.
            for key, value in record["attestation"].items():
                if key in ("verifier_version", "verifier_sha256"):
                    continue  # Observed verifier identity is validated, not pinned upstream.
                for replacement in (None, "0" * 64 if isinstance(value, str) else value + 1):
                    with self.subTest(field=key, replacement=replacement):
                        bad = copy.deepcopy(record)
                        if replacement is None:
                            del bad["attestation"][key]
                        else:
                            bad["attestation"][key] = replacement
                        rejected(bad)
            for key, invalid in (
                ("verifier_version", (None, "", "v2.83.0", "02.83.0", "2.83", "2.83.0-dev",
                                      "2.83.0\n", "1" * 65 + ".0.0", 283, [])),
                ("verifier_sha256", (None, "", "a" * 63, "a" * 65, "g" * 64, "A" * 64, 123, [])),
            ):
                bad = copy.deepcopy(record)
                del bad["attestation"][key]
                rejected(bad)
                for value in invalid:
                    with self.subTest(field=key, value=value):
                        bad["attestation"][key] = value
                        rejected(bad)
            for section in ("archive", "runtime"):
                for key, value in record[section].items():
                    for replacement in (None, "0" * 64 if isinstance(value, str) else value + 1):
                        with self.subTest(section=section, field=key, replacement=replacement):
                            bad = copy.deepcopy(record)
                            if replacement is None:
                                del bad[section][key]
                            else:
                                bad[section][key] = replacement
                            rejected(bad)
            bad = copy.deepcopy(record)
            # An internally consistent, but unpinned archive and subject is not enough.
            bad["archive"]["sha256"] = bad["attestation"]["subject_sha256"] = "0" * 64
            rejected(bad)
            manual_record = copy.deepcopy(record)
            manual_record["attestation"]["status"] = "not_attempted"
            manual_record["attestation"]["bundle_sha256"] = None
            manual_record["attestation"]["bundle_bytes"] = None
            manual_record["attestation"]["verifier_version"] = None
            manual_record["attestation"]["verifier_sha256"] = None
            manual = check(manual_record)
            self.assertFalse(manual["attestation_verified"])
            self.assertEqual(manual["attestation_status"], "not_attempted")
            for key in ("verifier_version", "verifier_sha256"):
                self.assertIsNone(manual[key])
                for value in ("absent", record["attestation"][key], "", False):
                    with self.subTest(manual_field=key, value=value):
                        bad = copy.deepcopy(manual_record)
                        if value == "absent":
                            del bad["attestation"][key]
                        else:
                            bad["attestation"][key] = value
                        rejected(bad)
            library.write_bytes(b"different staged library")
            rejected(record)
            rejected(manual_record)
            library.unlink()
            rejected(record)

    def test_native_evidence_binds_actual_stage_bytes_and_fails_closed(self):
        with tempfile.TemporaryDirectory() as directory:
            stage = Path(directory) / "stage"
            stage.mkdir()
            payload, proof = stage / "Iris", stage / "SYNTHETIC-EVIDENCE.txt"
            payload.write_bytes(b"synthetic executable, NOT a real release")
            proof.write_text("synthetic link/source/license/notice evidence; NOT legal approval")
            copyright = Path(directory) / "copyright"
            copyright.write_text("SYNTHETIC OS package copyright; NOT production license evidence")
            sidecar = Path(directory) / "closure.json"
            ref = lambda p: dict(path=str(p), sha256=module.Audit.sha256_file(p))
            payload_ref, proof_ref = ref(payload), ref(proof)
            modes = ("static", "embedded", "dynamic", "dlopen")
            value = dict(schema=1, artifacts=[dict(file=ref(p), coverage={
                mode: dict(components=[mode] if p == payload else [], evidence=[proof_ref])
                for mode in modes}) for p in (payload, proof)], components=[dict(
                    id=mode, artifact=payload_ref, mode=mode, name="synthetic-" + mode,
                    source=dict(origin="https://example.invalid/synthetic", revision="test-revision", evidence=[proof_ref]),
                    modifications=dict(status="unmodified", evidence=[proof_ref]),
                    license=dict(id="MIT", disposition="allowed", evidence=[ref(copyright)]),
                    obligations={key: dict(status="provided", evidence=[proof_ref])
                                 for key in ("notice", "source", "relinking")}) for mode in modes])

            def collect(content=None, **limits):
                if content is not None:
                    sidecar.write_text(content)
                report = audit(max_native_components=16, **limits)
                report.file(payload, native=True)
                report.file(copyright, text=True)
                report.native_evidence(stage, sidecar)
                return report

            report = collect(json.dumps(value))
            self.assertFalse(any(r["kind"] == "missing" for r in report.records), report.records)
            closure = next(r["evidence"] for r in report.records if r["kind"] == "native-closure")
            self.assertEqual(len(module.validate_closure(closure, report.records, 256, 16)), 4)
            # Reusing the same sidecar after a proof or payload change must not pass.
            for path in (proof, payload, copyright):
                original = path.read_bytes()
                path.write_bytes(original + b"tampered")
                failed = collect()
                self.assertTrue(any(r["kind"] == "missing" for r in failed.records))
                self.assertFalse(any(r["kind"] == "native-closure" for r in failed.records))
                path.write_bytes(original)
            def path_only(item):
                if isinstance(item, list):
                    return [path_only(child) for child in item]
                if isinstance(item, dict):
                    if set(item) == {"path", "sha256"}:
                        return dict(path=item["path"] if item["path"] == str(copyright) else Path(item["path"]).name)
                    return {key: path_only(child) for key, child in item.items()}
                return item

            manifest = path_only(value)
            for path in (payload, proof):
                original = path.read_bytes()
                path.write_bytes(original + b"new build")
                fresh = collect(json.dumps(manifest))
                self.assertFalse(any(r["kind"] == "missing" for r in fresh.records))
                inventory = next(r for r in fresh.records if r["kind"] == "staged-file" and r["path"] == str(path))
                self.assertEqual(inventory["bytes"], len(original + b"new build"))
                self.assertEqual(inventory["sha256"], module.Audit.sha256_file(path))
                path.write_bytes(original)
            for bad_path in ("../Iris", "./Iris", "dir//Iris", "dir/../Iris", "dir\\Iris",
                             "C:/Iris", "Iris/", "absent", "Iri*", "Iris\n", ""):
                invalid = copy.deepcopy(manifest)
                invalid["artifacts"][0]["file"]["path"] = bad_path
                failed = collect(json.dumps(invalid))
                self.assertTrue(any(r["kind"] == "missing" for r in failed.records), bad_path)
                self.assertFalse(any(r["kind"] == "native-closure" for r in failed.records), bad_path)
            # Supporting references cannot read arbitrary, uninventoried filesystem paths.
            invalid = copy.deepcopy(manifest)
            invalid["components"][0]["source"]["evidence"] = [dict(path="/etc/passwd")]
            self.assertTrue(any(r["kind"] == "missing" for r in collect(json.dumps(invalid)).records))
            collect(json.dumps(value))
            extra = stage / "unlisted"
            extra.write_bytes(b"unlisted payload")
            self.assertTrue(any(r["kind"] == "missing" for r in collect().records))
            extra.unlink()
            for content in ('{"schema":1,"schema":1}', '{"schema":1,"complete":true}',
                            json.dumps(dict(value, schema=2)), 'true'):
                failed = collect(content)
                self.assertTrue(any(r["kind"] == "missing" for r in failed.records))
                self.assertFalse(any(r["kind"] == "native-closure" for r in failed.records))
            failed = collect(json.dumps(value), max_native_files=1)
            self.assertTrue(any(r["kind"] == "missing" for r in failed.records))
            failed = collect(json.dumps(value), max_report_bytes=256)
            self.assertFalse(any(r["kind"] == "native-closure" for r in failed.records))
            self.assertTrue(failed.omitted or any(r["kind"] == "missing" for r in failed.records))
            sidecar.unlink()
            self.assertTrue(any(r["kind"] == "missing" for r in collect().records))

    def test_cli_missing_outputs_is_bounded_evidence_not_approval(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "audit.json"
            command = [sys.executable, str(ROOT / "scripts/release-audit.py"), "linux", "--output", str(output)]
            name = "IRIS_RELEASE_AUDIT_MAX_TEXT_FILE_BYTES"
            env = dict(os.environ, IRIS_RELEASE_AUDIT_MAX_REPORT_BYTES="8192",
                       IRIS_RELEASE_AUDIT_MAX_COMMAND_BYTES="32768", IRIS_PDFIUM_ATTESTATION_VERIFIED="true")
            env.pop(name, None)
            subprocess.run(command, cwd=directory, env=env, check=True)
            self.assertLessEqual(output.stat().st_size, 8192)
            report = json.loads(output.read_text())
            self.assertEqual(report["limits"]["max_command_bytes"], 32768)
            self.assertEqual(report["limits"]["max_text_file_bytes"], 131072)
            self.assertNotIn("cargo_notices_manifest", report["limits"])
            self.assertNotIn("require_cargo_notices", report["limits"])
            env[name] = "4096"
            for flags, limit in (([], 4096), (["--max-text-file-bytes", "8192"], 8192)):
                with self.subTest(flags=flags):
                    subprocess.run(command + flags, cwd=directory, env=env, check=True)
                    self.assertEqual(json.loads(output.read_text())["limits"]["max_text_file_bytes"], limit)
            self.assertTrue(any(r["kind"] == "missing" for r in report["records"]))
            self.assertIn("NOT approval", report["records"][0]["note"])
            pdfium = next(r for r in report["records"] if r["kind"] == "provenance-check")
            self.assertFalse(pdfium["attestation_verified"])
            self.assertEqual(pdfium["attestation_status"], "unknown")


class BundledLinuxClosure(unittest.TestCase):
    def test_staged_elfs_skip_dpkg_and_keep_external_owner_check(self):
        with tempfile.TemporaryDirectory() as directory:
            base = Path(directory)
            stage = base / "dist/linux"
            executable = stage / "Iris.AppDir/usr/bin/Iris"
            library = stage / "Iris.AppDir/usr/lib/iris/libavcodec.so.60"
            external = base / "system/libgcc_s.so.1"
            for path in (executable, library, external):
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(b"synthetic " + path.name.encode())
            staged = {str(executable), str(library)}
            for owned in (True, False):
                with self.subTest(owned=owned):
                    report = audit()
                    calls = []

                    def command(*argv):
                        calls.append(argv)
                        if argv[0] == "ldd":
                            if argv[-1] == str(executable):
                                return (f"{library.name} => {library} (0x1)\n"
                                        f"libgcc_s.so.1 => {external} (0x2)\n")
                            return "linux-vdso.so.1 (0x00007fff)\n"
                        if argv[:2] == ("dpkg-query", "-S") and owned and argv[-1] == str(external):
                            return "libgcc-s1:amd64: " + str(external) + "\n"
                        return ""

                    with patch.object(report, "command", side_effect=command):
                        report.linux([executable], stage=stage)
                    self.assertEqual(report.bundled, [executable.resolve(), library.resolve()])
                    self.assertFalse(any(argv[:2] == ("dpkg-query", "-S") and argv[-1] in staged
                                         for argv in calls))
                    self.assertEqual([argv[-1] for argv in calls
                                      if argv[:2] == ("dpkg-query", "-S")], [str(external)])
                    self.assertTrue(staged.issubset(
                        {row["path"] for row in report.records if row["kind"] == "native-file"}))
                    self.assertFalse(staged & {row.get("path") for row in report.records
                                               if row["kind"] == "system-dependency"})
                    missing = {(row.get("path"), row.get("reason")) for row in report.records
                               if row["kind"] == "missing"}
                    if owned:
                        self.assertFalse(missing, report.records)
                        self.assertEqual(next(row for row in report.records
                                              if row["kind"] == "system-dependency"),
                                         dict(kind="system-dependency", platform="linux",
                                              path=str(external),
                                              sha256=module.Audit.sha256_file(external),
                                              package="libgcc-s1", owner="libgcc-s1:amd64"))
                    else:
                        self.assertEqual(missing, {(str(external),
                                                   "no Debian package owner for external native file")})

    def test_bundled_paths_require_byte_bound_reviewed_coverage(self):
        with tempfile.TemporaryDirectory() as directory:
            stage = Path(directory)
            library = stage / "libavcodec.so.60"
            library.write_bytes(b"synthetic bundled bytes")
            spelling, sha = str(library), module.Audit.sha256_file(library)
            report = audit()
            with patch.object(report, "closure", return_value=iter([library])),                     patch.object(report, "command", return_value=""):
                report.linux([library], stage=stage)
            self.assertEqual(report.bundled, [library.resolve()])
            report.file(library, native=True)  # closure()'s byte-bound inventory
            original = list(report.records)

            def sidecar(digest=None, ids=("ffmpeg-avcodec",), modes=("dynamic",)):
                return dict(schema=1, artifacts=[dict(file=dict(path=spelling,
                                                                sha256=digest or sha),
                                                      coverage={mode: dict(components=list(ids), evidence=[])
                                                                for mode in modes})],
                            components=[dict(id="ffmpeg-avcodec", mode="dynamic",
                                             artifact=dict(path=spelling, sha256=sha), name="synthetic")])

            def check(value=None):
                fresh = audit()
                fresh.records = copy.deepcopy(original)
                fresh.bundled = list(report.bundled)
                if value is not None:
                    fresh.add("native-closure", evidence=value)
                fresh.verify_bundled_native_evidence()
                return [row for row in fresh.records if row["kind"] == "missing"]

            valid = check(sidecar())
            self.assertFalse(valid, valid)
            for value, expected in (
                    (sidecar(digest="b" * 64), "matching native-closure artifact hash"),
                    (sidecar(ids=(), modes=()), "native-closure coverage"),
                    (sidecar(ids=("unlisted",)), "native-closure coverage"),
                    (dict(schema=1, artifacts=[], components=[]), "native-closure artifact"),
                    (None, "native-closure artifact")):
                with self.subTest(expected=expected):
                    missing = check(value)
                    self.assertEqual(len(missing), 1, missing)
                    self.assertEqual(missing[0]["path"], spelling)
                    self.assertIn(expected, missing[0]["reason"])


    def test_linux_main_stage_and_verifier_gate_end_to_end(self):
        # Gate-level regression for auditor finding seq 38: the production
        # linux wiring (stage=directory) and verify_bundled_native_evidence()
        # must both run inside release-audit.py main(). Existing unit tests call
        # those methods directly, so removing either line from main() would not
        # fail. This test exercises main() end to end offline and fails if
        # either wiring is removed. Only external inspectors are patched
        # (git/rustc/cargo/readelf/ldd/dpkg/apt and the producer ldd/nm
        # helpers); Audit.linux/native_evidence/verify_bundled_native_evidence
        # and posix-native-evidence.py run for real. No network, no real cargo.
        host = "x86_64-unknown-linux-gnu"
        natives = ("Iris.AppDir/usr/bin/Iris",
                   "Iris.AppDir/usr/lib/iris/libpdfium.so",
                   "Iris.AppDir/usr/lib/iris/libavcodec.so.62",
                   "Iris.AppDir/usr/lib/iris/libavformat.so.61",
                   "Iris.AppDir/usr/lib/iris/libavutil.so.60",
                   "Iris.AppDir/usr/lib/iris/libswscale.so.8")
        ffmpeg_libs = [name.rsplit("/", 1)[-1] for name in natives
                       if module.ffmpeg_component(name) is not None]
        self.assertEqual(set(ffmpeg_libs),
                         {"libavcodec.so.62", "libavformat.so.61",
                          "libavutil.so.60", "libswscale.so.8"})
        def write_file(root, name, native=False):
            path = root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            if native:
                path.write_bytes(b"\x7fELF" + b"synthetic native bytes, NOT a release binary")
            else:
                path.write_text("synthetic review evidence, NOT legal approval\n", encoding="utf-8")
            return path
        def configured_runtime_packages():
            crate_config = json.loads((ROOT / "packaging/third-party-notices/crates.json").read_text(encoding="utf-8"))
            rows = [row for key in ("clarifications", "public_dedications")
                    for row in crate_config[key] if "x86_64-unknown-linux-gnu" in row["targets"]]
            result = {}
            for row in rows:
                result[(row["package"], row["version"])] = row["declared_expression"]
            return result
        def cargo_metadata_fixture():
            root_id = "path+$WORKSPACE/crates/ui-shell#iris-ui-shell@0.4.0"
            third_id = "registry+https://example.invalid/index#third@0.4.0"
            packages = [
                dict(id=root_id, name="iris-ui-shell", version="0.4.0", source=None,
                     manifest_path=str(ROOT / "crates/ui-shell/Cargo.toml"),
                     license=None, license_file=None, targets=[dict(kind=["lib"])]),
                dict(id=third_id, name="third", version="0.4.0",
                     source="registry+https://example.invalid/index",
                     manifest_path="/cache/third/Cargo.toml",
                     license="MIT OR Apache-2.0", license_file=None, targets=[dict(kind=["lib"])]),
                dict(id="registry+https://example.invalid/index#openjpeg2-pure-rs@0.1.1",
                     name="openjpeg2-pure-rs", version="0.1.1",
                     source="registry+https://example.invalid/index",
                     manifest_path="/cache/openjpeg2-pure-rs/Cargo.toml",
                     license="BSD-2-Clause", license_file=None, targets=[dict(kind=["lib"])]),
            ]
            configured = configured_runtime_packages()
            configured[("third", "0.4.0")] = "MIT OR Apache-2.0"
            configured[("openjpeg2-pure-rs", "0.1.1")] = "BSD-2-Clause"
            for (name, version), expression in sorted(configured.items()):
                if any(package["name"] == name and package["version"] == version for package in packages):
                    continue
                packages.append(dict(
                    id=f"registry+https://example.invalid/index#{name}@{version}",
                    name=name, version=version, source="registry+https://example.invalid/index",
                    manifest_path=f"/cache/{name}/Cargo.toml", license=expression,
                    license_file=None, targets=[dict(kind=["lib"])],
                ))
            return dict(packages=packages, resolve=dict(root=None, nodes=[]), workspace_members=["iris-ui-shell"])
        def cargo_tree_fixture():
            packages = cargo_metadata_fixture()["packages"][1:]
            children = [f"|-- {row['name']} v{row['version']} (registry+https://example.invalid/index)|"
                        for row in packages]
            return "iris-ui-shell v0.4.0 (/workspace/crates/ui-shell)|\n" + "\n".join(children) + "\n"
        with tempfile.TemporaryDirectory() as directory:
            base = Path(directory)
            cwd = base / "work"
            stage = cwd / "dist" / "linux"
            stage.mkdir(parents=True)
            policy_spec = importlib.util.spec_from_file_location("release_policy_gate", ROOT / "scripts/release-policy.py")
            policy_module = importlib.util.module_from_spec(policy_spec)
            policy_spec.loader.exec_module(policy_module)
            producer_spec = importlib.util.spec_from_file_location("posix_native_evidence_gate", ROOT / "scripts/posix-native-evidence.py")
            producer = importlib.util.module_from_spec(producer_spec)
            producer_spec.loader.exec_module(producer)
            mapping = json.loads((ROOT / "packaging/native-evidence/linux-mapping.json").read_text(encoding="utf-8"))
            for name in mapping["evidence_files"]:
                if name.endswith("PROVENANCE.json"):
                    continue
                write_file(stage, name)
            for name in natives:
                write_file(stage, name, native=True)
            for name in ("Iris.AppDir/AppRun", "Iris.AppDir/iris.desktop", "Iris.AppDir/iris.png",
                         "Iris.AppDir/usr/share/applications/iris.desktop",
                         "Iris.AppDir/usr/share/icons/hicolor/256x256/apps/iris.png",
                         "Iris.AppDir/usr/share/doc/iris/pdfium/args.gn",
                         "Iris.AppDir/usr/share/doc/iris/pdfium/licenses/pdfium.txt",
                         "Iris.AppDir/usr/share/doc/iris/ffmpeg/config.h",
                         "ffmpeg-audit.json", "Iris-linux-appdir.tar.gz", "Iris-linux-appdir.tar.gz.sha256",
                         "iris_1.0_amd64.deb", "iris_1.0_amd64.deb.sha256"):
                write_file(stage, name)
            library = stage / "Iris.AppDir/usr/lib/iris/libpdfium.so"
            library_sha256 = hashlib.sha256(library.read_bytes()).hexdigest()
            asset = "pdfium-linux-x64.tgz"
            asset_bytes, asset_sha256 = module.PDFIUM_ARCHIVES[asset]
            pin = module.PDFIUM_ATTESTATION
            provenance = {"schema": 2,
                          "archive": {"asset": asset, "bytes": asset_bytes, "sha256": asset_sha256},
                          "runtime": {"path": "usr/lib/iris/libpdfium.so", "sha256": library_sha256},
                          "attestation": dict(pin, status="verified", subject_sha256=asset_sha256,
                                              bundle_sha256=pin["pin_sha256"],
                                              verifier_version="2.83.0", verifier_sha256="a" * 64)}
            (stage / "Iris.AppDir/usr/share/doc/iris/pdfium/PROVENANCE.json").write_text(json.dumps(provenance), encoding="utf-8")
            (cwd / "Cargo.lock").write_text("synthetic lock, NOT a release build\n", encoding="utf-8")
            (cwd / "Cargo.toml").write_text("[workspace]\n", encoding="utf-8")
            (cwd / "crates/ui-shell").mkdir(parents=True)
            (cwd / "crates/ui-shell/Cargo.toml").write_text('[package]\nname = "iris-ui-shell"\n', encoding="utf-8")
            sidecar = base / "native-evidence.json"
            with patch.object(producer, "external_dependencies", return_value={}):
                self.assertEqual(producer.main(["generate", "--platform", "linux", "--stage", str(stage),
                                                "--mapping", str(ROOT / "packaging/native-evidence/linux-mapping.json"),
                                                "--output", str(sidecar)]), 0)
            self.assertTrue(sidecar.is_file())
            def fake_command(self, *argv):
                if argv[0] == "git":
                    text = "deadbeef synthetic commit, NOT a release\n"
                    self.add("command", argv=list(argv), status=0, text=text, truncated=False)
                    return text
                if argv[0] == "rustc":
                    # NOTE: keep single host line for cargo_graph host parsing.
                    text = "rustc 1.82.0 (synthetic)\nbinary: rustc\ncommit-hash: synthetic\ncommit-date: synthetic\nhost: " + host + "\nrelease: 1.82.0\n"
                    self.add("command", argv=list(argv), status=0, text=text, truncated=False)
                    return text
                if argv[0] == "readelf":
                    self.add("command", argv=list(argv), status=0, text="", truncated=False)
                    return ""
                if argv[0] == "ldd":
                    target = argv[-1]
                    if target.endswith("/Iris.AppDir/usr/bin/Iris"):
                        lines = []
                        for libname in ffmpeg_libs:
                            libpath = (stage / "Iris.AppDir/usr/lib/iris" / libname).resolve()
                            lines.append(libname + " => " + str(libpath) + " (0x123)\n")
                        text = "".join(lines) + "\tlinux-vdso.so.1 (0x00007fff)\n"
                    else:
                        text = "\tlinux-vdso.so.1 (0x00007fff)\n"
                    self.add("command", argv=list(argv), status=0, text=text, truncated=False)
                    return text
                if argv[:2] == ("dpkg-query", "-S"):
                    self.add("command", argv=list(argv), status=0, text="", truncated=False)
                    return ""
                if argv[0] in ("apt-cache", "dpkg-query"):
                    self.add("command", argv=list(argv), status=0, text="", truncated=False)
                    return ""
                if len(argv) == 4 and argv[2] == "probe-library":
                    component = module.ffmpeg_component(argv[3])
                    assert component is not None, argv[3]
                    payload = {"library": argv[3],
                               component + "_configuration": "--enable-shared --disable-gpl --disable-version3 --disable-nonfree",
                               component + "_license": "LGPL version 2.1 or later"}
                    text = json.dumps(payload)
                    self.add("command", argv=list(argv), status=0, text=text, truncated=False)
                    return text
                self.add("command", argv=list(argv), status=0, text="", truncated=False)
                return ""
            def fake_bounded_cargo(self, argv, record_kind):
                if record_kind == "cargo-metadata-command":
                    data = json.dumps(cargo_metadata_fixture()).encode("utf-8")
                    self.add(record_kind, argv=argv, status=0, truncated=False, stdout_bytes=len(data), stderr="", stderr_truncated=False)
                    return data
                if record_kind == "cargo-tree-command":
                    data = cargo_tree_fixture().encode("utf-8")
                    self.add(record_kind, argv=argv, status=0, truncated=False, stdout_bytes=len(data), stderr="", stderr_truncated=False)
                    return data
                raise AssertionError(record_kind)
            def run_main(native_evidence, output):
                with patch.object(module.Audit, "command", fake_command), patch.object(module.Audit, "_bounded_cargo", fake_bounded_cargo):
                    with patch.object(sys, "argv", ["release-audit.py", "linux", "--output", str(output),
                                                    "--native-evidence", str(native_evidence), "--require-native-evidence"]):
                        return module.main()
            old_cwd = Path.cwd()
            os.chdir(cwd)
            try:
                output = cwd / "audit.json"
                self.assertEqual(run_main(sidecar, output), 0)
                report = json.loads(output.read_text(encoding="utf-8"))
                self.assertEqual(report["schema"], 2)
                self.assertEqual(report["platform"], "linux")
                missing = [row for row in report["records"] if row["kind"] == "missing"]
                self.assertEqual(missing, [], missing)
                policy = policy_module.load_policy(ROOT / "scripts/release-policy.json", 65536)
                workspace = policy_module.workspace_packages()
                graph_record = next(row for row in report["records"] if row["kind"] == "cargo-graph")
                report["records"].append(synthetic_cargo_notice_record(graph_record, "linux"))
                self.assertEqual(policy_module.validate(report, policy, workspace), [])
                closures = [row for row in report["records"] if row["kind"] == "native-closure"]
                self.assertEqual(len(closures), 1)
                components = module.validate_closure(closures[0]["evidence"], report["records"],
                                                     report["limits"]["max_native_files"],
                                                     report["limits"]["max_native_components"])
                covered = {component["artifact"]["path"] for component in components}
                native_paths = {row["path"] for row in report["records"] if row["kind"] == "native-file"}
                self.assertTrue(native_paths, "closure must inventory native files")
                self.assertTrue(native_paths <= covered, "every staged native ELF must have a reviewed component")
                probe_helper = audit()
                for name in natives:
                    spelling = probe_helper.clean(str((cwd / "dist/linux" / name).resolve()))
                    self.assertIn(spelling, covered, name)
                bundled = [(cwd / "dist/linux" / name).resolve() for name in natives]
                tampered = audit(max_native_components=4096)
                tampered.records = copy.deepcopy(report["records"])
                tampered.bundled = list(bundled)
                closure_index = next(index for index, row in enumerate(tampered.records) if row["kind"] == "native-closure")
                evidence = tampered.records[closure_index]["evidence"]
                victim = next(artifact for artifact in evidence["artifacts"] if "libavcodec.so.62" in artifact["file"]["path"])
                victim["file"]["sha256"] = "b" * 64
                tampered.verify_bundled_native_evidence()
                tampered_missing = [row for row in tampered.records if row["kind"] == "missing"]
                self.assertEqual(len(tampered_missing), 1, tampered_missing)
                self.assertEqual(tampered_missing[0]["path"], victim["file"]["path"])
                self.assertIn("matching native-closure artifact hash", tampered_missing[0]["reason"])
                tampered_sidecar = json.loads(sidecar.read_text(encoding="utf-8"))
                victim_rel = "Iris.AppDir/usr/lib/iris/libavcodec.so.62"
                victim_id = next(component["id"] for component in tampered_sidecar["components"] if component["artifact"]["path"] == victim_rel)
                tampered_sidecar["components"] = [component for component in tampered_sidecar["components"] if component["id"] != victim_id]
                for artifact in tampered_sidecar["artifacts"]:
                    if artifact["file"]["path"] == victim_rel:
                        for mode in artifact["coverage"]:
                            if victim_id in artifact["coverage"][mode]["components"]:
                                artifact["coverage"][mode]["components"].remove(victim_id)
                tampered_path = base / "tampered-native-evidence.json"
                tampered_path.write_text(json.dumps(tampered_sidecar), encoding="utf-8")
                tampered_output = cwd / "audit-tampered.json"
                self.assertEqual(run_main(tampered_path, tampered_output), 0)
                tampered_report = json.loads(tampered_output.read_text(encoding="utf-8"))
                self.assertTrue(any(row["kind"] == "native-closure" for row in tampered_report["records"]))
                rerun_missing = [row for row in tampered_report["records"] if row["kind"] == "missing"]
                self.assertEqual(len(rerun_missing), 1, rerun_missing)
                self.assertTrue(rerun_missing[0]["path"].endswith("/Iris.AppDir/usr/lib/iris/libavcodec.so.62"), rerun_missing)
                self.assertIn("reviewed native-closure coverage", rerun_missing[0]["reason"])
            finally:
                os.chdir(old_cwd)


class WindowsNativeEvidencePipeline(unittest.TestCase):
    """Producer evidence -> sealed manifest -> audit closure, all offline."""

    def fixture(self, directory):
        base = Path(directory)
        ev, stage, release = base / "evidence", base / "stage", base / "release"
        for path in (ev, stage, release):
            path.mkdir()
        dist = base / "dist" / "windows"
        (dist / "Iris").mkdir(parents=True)
        # Generate the reviewed plan from checked-in contracts. A checked-out
        # tree has no build/validation/evidence directory, so the fixture must
        # never depend on evidence produced by an earlier runner.
        inputs_path = ev / "validation-inputs.json"
        generated = subprocess.run(
            [sys.executable, str(ROOT / "scripts/windows-ffmpeg-validation-config.py"),
             str(inputs_path)], capture_output=True, text=True)
        self.assertEqual(generated.returncode, 0, generated.stderr)
        inputs = json.loads(inputs_path.read_text())
        names = ["Iris.exe", "avcodec-62.dll", "avformat-61.dll", "avutil-60.dll",
                 "pdfium.dll", "FFMPEG-NOTICE.md",
                 "ffmpeg-8.1.4.tar.xz", "ffmpeg-legal-notices.tar.gz",
                 "ffmpeg-build-materials.tar.gz", "pdfium-notices.tar.gz",
                 "ffmpeg-source-bundle.json"]
        notice = (ROOT / "packaging/windows/ffmpeg-README.md").read_text()
        for name in names:
            data = notice.encode() if name == "FFMPEG-NOTICE.md" else (name + " binary").encode()
            (stage / name).write_bytes(data)
            (dist / "Iris" / name).write_bytes(data)
        files = [dict(name=name, sha256=module.Audit.sha256_file(stage / name),
                      bytes=(stage / name).stat().st_size) for name in names]
        inventory = dict(roots=[str(stage)], files=files)
        (ev / "product-inventory.json").write_text(json.dumps(inventory))
        (ev / "pe-import-closure.json").write_text(json.dumps(dict(
            roots=["Iris.exe"], binaries=[name.lower() for name in names],
            imports=[{"from": "Iris.exe", "import": "avcodec-62.dll",
                      "resolution": "stage"}],
            unresolved=[],
            resolution_values=["system", "stage", "vc-redist", "os", "unresolved"],
            vc_imports=[], vc_self_test=dict(status="pass", dlls=[]))))
        assets = {}
        for name, key in (("Iris-windows.zip", "zip_sha256"),
                          ("Iris-windows-setup.exe", "installer_sha256")):
            data = (name + " bytes").encode()
            (release / name).write_bytes(data)
            (dist / name).write_bytes(data)
            digest = module.Audit.sha256_file(release / name)
            (dist / (name + ".sha256")).write_text(f"{digest}  {name}\r\n")
            assets[key] = digest
        (release / "product-inventory.json").write_text(json.dumps(inventory))
        (release / "release-package-result.json").write_text(json.dumps(dict(
            status="pass", entries=names, installer_source_count=len(names),
            inventory_equal=True, **assets)))
        return base, ev, release, stage, dist, names

    def run_evidence(self, *args):
        command = [sys.executable, str(ROOT / "scripts/windows-native-evidence.py"), *map(str, args)]
        return subprocess.run(command, capture_output=True, text=True)

    def add_native(self, ev, release, stage, dist, name):
        """Add one reviewed native DLL to every producer input and stage."""
        data = (name + " binary").encode()
        (stage / name).write_bytes(data)
        (dist / "Iris" / name).write_bytes(data)
        binding = dict(name=name, sha256=module.Audit.sha256_file(stage / name),
                       bytes=len(data))
        inventory = json.loads((ev / "product-inventory.json").read_text())
        inventory["files"].append(binding)
        (ev / "product-inventory.json").write_text(json.dumps(inventory))
        (release / "product-inventory.json").write_text(json.dumps(inventory))
        closure = json.loads((ev / "pe-import-closure.json").read_text())
        closure["binaries"].append(name)
        (ev / "pe-import-closure.json").write_text(json.dumps(closure))
        result = json.loads((release / "release-package-result.json").read_text())
        result["entries"].append(name)
        result["installer_source_count"] = len(result["entries"])
        (release / "release-package-result.json").write_text(json.dumps(result))

    def sealed(self, base, ev, release, stage, dist, output=None):
        prepared = self.run_evidence("prepare", "--evidence", ev, "--release", release,
                                     "--stage", stage, "--output", ev / "windows-native-evidence.json")
        self.assertEqual(prepared.returncode, 0, prepared.stderr)
        output = output or base / "windows-native-closure.json"
        sealed = self.run_evidence("seal", "--manifest", ev / "windows-native-evidence.json",
                                   "--evidence", ev, "--assets", release, "--dist", dist,
                                   "--product", dist / "Iris", "--output", output)
        return sealed, output

    def test_sealed_evidence_becomes_an_audit_closure(self):
        with tempfile.TemporaryDirectory() as directory:
            base, ev, release, stage, dist, names = self.fixture(directory)
            sealed, output = self.sealed(base, ev, release, stage, dist)
            self.assertEqual(sealed.returncode, 0, sealed.stderr)
            manifest = json.loads(output.read_text())
            self.assertEqual(set(manifest), {"schema", "artifacts", "components"})
            self.assertEqual(manifest["schema"], 1)
            self.assertEqual(len(manifest["artifacts"]), len(names) + 4)
            # The audit binds each reference to the exact staged bytes again.
            report = audit(max_native_components=64)
            for path in sorted(dist.rglob("*")):
                if path.is_file():
                    report.add("staged-file", path=str(path), bytes=path.stat().st_size,
                               sha256=module.Audit.sha256_file(path))
            native = dist / "Iris" / "Iris.exe"
            entry = dict(path=str(native), bytes=native.stat().st_size,
                         sha256=module.Audit.sha256_file(native))
            report.add("native-file", **entry)
            report.add("file", **entry)
            report.native_evidence(dist, output)
            self.assertFalse(any(row["kind"] == "missing" for row in report.records),
                             report.records)
            closure = next(row["evidence"] for row in report.records
                           if row["kind"] == "native-closure")
            components = module.validate_closure(closure, report.records, 256, 64)
            self.assertTrue(components)
            self.assertTrue(all(c["license"]["id"] in ("LGPL-2.1-or-later", "BSD-3-Clause")
                                for c in components))

    def test_missing_or_tampered_evidence_is_refused(self):
        with tempfile.TemporaryDirectory() as directory:
            base, ev, release, stage, dist, names = self.fixture(directory)
            sealed, output = self.sealed(base, ev, release, stage, dist)
            self.assertEqual(sealed.returncode, 0, sealed.stderr)
            for path in (ev / "pe-import-closure.json", ev / "validation-inputs.json",
                         release / "Iris-windows.zip", dist / "Iris" / "pdfium.dll",
                         dist / "Iris-windows.zip.sha256"):
                original = path.read_bytes()
                path.write_bytes(original + b"tampered")
                failed = self.run_evidence("seal", "--manifest",
                                           ev / "windows-native-evidence.json",
                                           "--evidence", ev, "--assets", release,
                                           "--dist", dist, "--product", dist / "Iris",
                                           "--output", base / "rejected.json")
                self.assertNotEqual(failed.returncode, 0, path.name)
                self.assertIn("refused", failed.stderr)
                self.assertFalse((base / "rejected.json").exists())
                path.write_bytes(original)
            (dist / "Iris" / "unlisted.dll").write_bytes(b"unlisted")
            failed = self.run_evidence("seal", "--manifest", ev / "windows-native-evidence.json",
                                       "--evidence", ev, "--assets", release, "--dist", dist,
                                       "--product", dist / "Iris", "--output", base / "rejected.json")
            self.assertNotEqual(failed.returncode, 0)
            self.assertFalse((base / "rejected.json").exists())
            failed = self.run_evidence("seal", "--manifest", base / "absent.json",
                                       "--evidence", ev, "--assets", release, "--dist", dist,
                                       "--product", dist / "Iris", "--output", base / "rejected.json")
            self.assertNotEqual(failed.returncode, 0)
            self.assertFalse((base / "rejected.json").exists())

    def test_missing_staged_root_is_refused_with_case_folded_closure(self):
        with tempfile.TemporaryDirectory() as directory:
            base, ev, release, stage, dist, names = self.fixture(directory)
            closure = json.loads((ev / "pe-import-closure.json").read_text())
            self.assertIn("iris.exe", closure["binaries"])
            closure["binaries"].remove("iris.exe")
            (ev / "pe-import-closure.json").write_text(json.dumps(closure))
            output = ev / "rejected.json"
            prepared = self.run_evidence("prepare", "--evidence", ev, "--release", release,
                                         "--stage", stage, "--output", output)
            self.assertNotEqual(prepared.returncode, 0)
            self.assertIn("required staged roots", prepared.stderr)
            self.assertFalse(output.exists())

    def test_unknown_native_dll_in_reviewed_inventory_is_refused(self):
        with tempfile.TemporaryDirectory() as directory:
            base, ev, release, stage, dist, names = self.fixture(directory)
            sealed, output = self.sealed(base, ev, release, stage, dist)
            self.assertEqual(sealed.returncode, 0, sealed.stderr)
            name = "evil.dll"
            self.add_native(ev, release, stage, dist, name)
            prepared = self.run_evidence("prepare", "--evidence", ev, "--release", release,
                                         "--stage", stage, "--output", ev / "rejected.json")
            self.assertNotEqual(prepared.returncode, 0)
            self.assertIn(name, prepared.stderr)
            self.assertFalse((ev / "rejected.json").exists())
            # The earlier sealed manifest cannot admit a shipped file it never reviewed.
            sealed = self.run_evidence("seal", "--manifest", ev / "windows-native-evidence.json",
                                       "--evidence", ev, "--assets", release, "--dist", dist,
                                       "--product", dist / "Iris", "--output", base / "rejected.json")
            self.assertNotEqual(sealed.returncode, 0)
            self.assertFalse((base / "rejected.json").exists())

    def test_unrecognized_ffmpeg_like_dlls_are_refused_by_prepare(self):
        # A filename starting like an FFmpeg library is not a license claim:
        # probe selection, policy and evidence must share one recognizer.
        for name in ("avcodec-extra.dll", "postproc-57.dll"):
            with self.subTest(name=name), tempfile.TemporaryDirectory() as directory:
                base, ev, release, stage, dist, names = self.fixture(directory)
                self.assertIsNone(module.ffmpeg_component(name))
                self.add_native(ev, release, stage, dist, name)
                output = ev / "rejected.json"
                prepared = self.run_evidence("prepare", "--evidence", ev,
                                             "--release", release, "--stage", stage,
                                             "--output", output)
                self.assertNotEqual(prepared.returncode, 0)
                self.assertIn(name, prepared.stderr)
                self.assertFalse(output.exists())

    def test_shared_recognizer_assigns_the_ffmpeg_component(self):
        with tempfile.TemporaryDirectory() as directory:
            base, ev, release, stage, dist, names = self.fixture(directory)
            added = "libavcodec-62.dll"
            self.add_native(ev, release, stage, dist, added)
            prepared = self.run_evidence("prepare", "--evidence", ev,
                                         "--release", release, "--stage", stage,
                                         "--output", ev / "windows-native-evidence.json")
            self.assertEqual(prepared.returncode, 0, prepared.stderr)
            manifest = json.loads((ev / "windows-native-evidence.json").read_text())
            components = {row["artifact"]["path"]: row for row in manifest["components"]}
            self.assertIn("Iris/" + added, components)
            component = module.ffmpeg_component(added)
            self.assertEqual(component, "avcodec")
            for name in ("avcodec-62.dll", added):
                row = components["Iris/" + name]
                self.assertEqual(row["name"], "FFmpeg " + component)
                self.assertEqual(row["license"]["id"], "LGPL-2.1-or-later")
                self.assertEqual(row["license"]["disposition"], "review")
            ids = [row["id"] for row in manifest["components"]]
            self.assertEqual(len(ids), len(set(ids)))
            sealed, output = self.sealed(base, ev, release, stage, dist)
            self.assertEqual(sealed.returncode, 0, sealed.stderr)

    def test_uncovered_native_artifact_is_refused_at_seal(self):
        with tempfile.TemporaryDirectory() as directory:
            base, ev, release, stage, dist, names = self.fixture(directory)
            sealed, output = self.sealed(base, ev, release, stage, dist)
            self.assertEqual(sealed.returncode, 0, sealed.stderr)
            name = "Iris/zlib1.dll"
            data = b"unlicensed shipped dll"
            (dist / name).write_bytes(data)
            manifest = json.loads((ev / "windows-native-evidence.json").read_text())
            manifest["artifacts"].append(dict(
                file=dict(path=name, sha256=module.Audit.sha256_file(dist / name)),
                coverage=manifest["artifacts"][0]["coverage"]))
            manifest["expected_bytes"][name] = len(data)
            (ev / "crafted.json").write_text(json.dumps(manifest))
            sealed = self.run_evidence("seal", "--manifest", ev / "crafted.json",
                                       "--evidence", ev, "--assets", release, "--dist", dist,
                                       "--product", dist / "Iris", "--output", base / "rejected.json")
            self.assertNotEqual(sealed.returncode, 0)
            self.assertIn(name, sealed.stderr)
            self.assertFalse((base / "rejected.json").exists())

    def test_audit_fails_closed_when_closure_is_required(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "audit.json"
            command = [sys.executable, str(ROOT / "scripts/release-audit.py"), "windows",
                       "--output", str(output),
                       "--native-evidence", str(Path(directory) / "absent.json")]
            missing = subprocess.run(command + ["--require-native-evidence"],
                                     cwd=directory, capture_output=True, text=True)
            self.assertNotEqual(missing.returncode, 0)
            self.assertIn("native evidence required but absent or invalid", missing.stderr)
            self.assertFalse(output.exists())
            # The default collector stays report-only for the other platforms.
            allowed = subprocess.run(command, cwd=directory, capture_output=True, text=True)
            self.assertEqual(allowed.returncode, 0, allowed.stderr)
            report = json.loads(output.read_text())
            self.assertTrue(any(row["kind"] == "missing" for row in report["records"]))
            self.assertFalse(any(row["kind"] == "native-closure" for row in report["records"]))



class InstalledWindowsPayload(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        script = ROOT / "scripts/windows-installed-smoke.py"
        spec = importlib.util.spec_from_file_location("windows_installed_smoke", script)
        cls.smoke = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(cls.smoke)

    def stage(self, root, *, owned=(), extra=()):
        install = Path(root, "install")
        install.mkdir()
        verified = Path(root, "verified")
        verified.mkdir()
        product = {
            "Iris.exe": b"iris executable",
            "pdfium.dll": b"pdfium library",
            "FFMPEG-NOTICE.md": b"runtime notice",
        }
        for name, contents in product.items():
            (install / name).write_bytes(contents)
        inventory = {
            "roots": [],
            "files": [{"name": name, "sha256": hashlib.sha256(contents).hexdigest(),
                       "bytes": len(contents)} for name, contents in product.items()],
        }
        inventory_path = verified / "product-inventory.json"
        inventory_path.write_text(json.dumps(inventory), encoding="utf-8")
        setup = Path(root, "Iris-windows-setup.exe")
        setup.write_bytes(b"exact setup bytes")
        result_path = verified / "release-package-result.json"
        result_path.write_text(json.dumps({
            "status": "pass",
            "entries": list(product),
            "installer_sha256": hashlib.sha256(setup.read_bytes()).hexdigest(),
            "installer_bytes": setup.stat().st_size,
        }), encoding="utf-8")
        for name in owned:
            (install / name).write_bytes(b"installer generated")
        for name in extra:
            (install / name).write_bytes(b"unexpected payload")
        return install, inventory_path, result_path, setup

    def check(self, paths):
        return self.smoke.verify_install(*paths)

    def test_matching_installed_payload_passes_with_bounded_installer_owned_files(self):
        with tempfile.TemporaryDirectory() as root:
            paths = self.stage(root, owned=("unins000.exe", "unins000.dat", "unins000.msg"))
            record = self.check(paths)
            self.assertEqual(record["status"], "pass")
            self.assertEqual(record["product_entries"], 3)
            self.assertEqual(record["matched_entries"], 3)
            self.assertEqual(record["installer_sha256"], hashlib.sha256(b"exact setup bytes").hexdigest())
            self.assertEqual(record["inventory_sha256"],
                             hashlib.sha256(paths[1].read_bytes()).hexdigest())
            self.assertEqual([row["name"] for row in record["installer_owned"]],
                             ["unins000.dat", "unins000.exe", "unins000.msg"])
            for row in record["installer_owned"]:
                self.assertEqual(row["sha256"], hashlib.sha256(b"installer generated").hexdigest())

    def test_missing_or_modified_inventory_fails_closed(self):
        for mode in ("missing", "malformed", "hash", "bytes", "entry_removed", "installed_file_removed"):
            with tempfile.TemporaryDirectory() as root, self.subTest(mode=mode):
                paths = self.stage(root)
                install, inventory_path, _, _ = paths
                if mode == "missing":
                    inventory_path.unlink()
                elif mode == "malformed":
                    inventory_path.write_text("{not json", encoding="utf-8")
                elif mode == "installed_file_removed":
                    (install / "pdfium.dll").unlink()
                else:
                    inventory = json.loads(inventory_path.read_text())
                    if mode == "hash":
                        inventory["files"][0]["sha256"] = "0" * 64
                    elif mode == "bytes":
                        inventory["files"][0]["bytes"] += 1
                    elif mode == "entry_removed":
                        inventory["files"].pop()
                    inventory_path.write_text(json.dumps(inventory), encoding="utf-8")
                with self.assertRaises(ValueError):
                    self.check(paths)

    def test_unexpected_file_fails_unless_explicitly_installer_owned(self):
        with tempfile.TemporaryDirectory() as root:
            self.assertEqual(self.check(self.stage(root, owned=("unins000.exe",)))["status"], "pass")
        for name in ("surprise.dll", "preview_corpus_smoke.exe", "rustc.exe"):
            with tempfile.TemporaryDirectory() as root, self.subTest(name=name):
                with self.assertRaises(ValueError):
                    self.check(self.stage(root, extra=(name,)))
        with tempfile.TemporaryDirectory() as root:
            paths = self.stage(root, owned=("unins000.exe",))
            with patch.object(self.smoke, "MAX_INSTALLER_OWNED_BYTES", 2):
                with self.assertRaises(ValueError):
                    self.check(paths)
        with tempfile.TemporaryDirectory() as root:
            paths = self.stage(root)
            (paths[0] / "nested").mkdir()
            with self.assertRaises(ValueError):
                self.check(paths)

    def test_cli_writes_bound_evidence_and_fails_closed(self):
        with tempfile.TemporaryDirectory() as root:
            paths = self.stage(root, owned=("unins000.exe",))
            output = Path(root, "audit/windows-installer-smoke.json")
            def invoke():
                args = ["verify", "--install-dir", str(paths[0]), "--inventory", str(paths[1]),
                        "--result", str(paths[2]), "--setup", str(paths[3]), "--output", str(output)]
                with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
                    return self.smoke.main(args)
            self.assertEqual(invoke(), 0)
            record = json.loads(output.read_text())
            self.assertEqual(record["status"], "pass")
            self.assertEqual(record["installer_sha256"], hashlib.sha256(b"exact setup bytes").hexdigest())
            paths[3].write_bytes(b"tampered setup bytes")
            self.assertEqual(invoke(), 1)
            self.assertEqual(json.loads(output.read_text())["status"], "fail")

    def test_startup_cli_binds_evidence_and_cleans_up_on_every_outcome(self):
        for mode, error in (
            ("success", None),
            ("launch-error", "could not launch installed Iris.exe"),
            ("no-window", "did not sustain a visible, non-minimized window within 3s"),
            ("changing-window", "did not sustain a visible, non-minimized window within 3s"),
            ("probe-error", "could not enumerate top-level windows"),
            ("early-exit", "Iris exited (7)"),
            ("reap-error", "could not terminate and reap installed Iris.exe"),
            ("wrong-setup", "differs from exported installer"),
            ("wrong-payload", "installed product file differs"),
        ):
            with tempfile.TemporaryDirectory(prefix="test Iris ") as root, self.subTest(mode=mode):
                paths = self.stage(root, owned=("unins000.exe",))
                if mode == "wrong-setup":
                    paths[3].write_bytes(b"another setup")
                if mode == "wrong-payload":
                    (paths[0] / "Iris.exe").write_bytes(b"another executable")
                output = Path(root, "audit/windows-installer-startup.json")
                payload = output.with_name("windows-installer-smoke.json")
                args = ["startup", "--install-dir", str(paths[0]), "--inventory", str(paths[1]),
                        "--result", str(paths[2]), "--setup", str(paths[3]), "--output", str(output),
                        "--payload-output", str(payload), "--timeout-seconds", "3", "--visible-seconds", "2"]
                clock = 0.0
                work = None
                returncode = 7 if mode == "early-exit" else None
                child = Mock(pid=313, returncode=returncode)
                child.poll.return_value = returncode

                def sleep(seconds):
                    nonlocal clock
                    clock += seconds

                def spawn(argv, *, executable, cwd, env, stdin, stdout, stderr):
                    nonlocal work
                    work = argv[1].parent
                    self.assertEqual(executable, paths[0] / "Iris.exe")
                    self.assertEqual(argv, [executable, work / "fixture"])
                    self.assertEqual(cwd, argv[1])
                    self.assertEqual(list(cwd.iterdir()), [cwd / "example.txt"])
                    self.assertTrue((cwd / "example.txt").stat().st_size > 0)
                    for key in ("HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA", "TEMP", "TMP"):
                        directory = Path(env[key])
                        self.assertTrue(directory.is_dir())
                        self.assertEqual(directory.parent, work)
                    self.assertNotIn("IRIS_TEST_UNRELATED", env)
                    self.assertEqual((stdin, stdout, stderr), (subprocess.DEVNULL,) * 3)
                    if mode == "launch-error":
                        raise OSError(f"runner-specific path {root}")
                    return child

                def probe(pid):
                    self.assertEqual(pid, child.pid)
                    if mode == "probe-error":
                        raise self.smoke.WindowError("window_enumeration_failed",
                                                     "could not enumerate top-level windows in the runner session")
                    if mode in ("success", "reap-error"):
                        # Ignore initial absence, then sustain the same HWND.
                        return {111} if clock >= 0.25 else set()
                    if mode == "changing-window":
                        return {111 + int(clock * 4) % 2} if clock < 1.5 else (
                            {111} if clock != 2 else set())
                    return set()

                def wait(timeout):
                    self.assertTrue(work.is_dir())
                    if mode == "reap-error":
                        raise subprocess.TimeoutExpired(str(paths[0] / "Iris.exe"), timeout)

                child.wait.side_effect = wait
                stderr = io.StringIO()
                with (patch.object(self.smoke.sys, "platform", "win32"),
                      patch.object(self.smoke.sys, "getwindowsversion",
                                   return_value=Mock(platform_version=(10, 0, 26100)), create=True),
                      patch.object(self.smoke.tempfile, "tempdir", root),
                      patch.dict(self.smoke.os.environ, {"IRIS_TEST_UNRELATED": "synthetic"}),
                      patch.object(self.smoke.subprocess, "Popen", side_effect=spawn) as popen,
                      patch.object(self.smoke, "window_probe", return_value=probe),
                      patch.object(self.smoke.time, "monotonic", side_effect=lambda: clock),
                      patch.object(self.smoke.time, "sleep", side_effect=sleep),
                      contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(stderr)):
                    self.assertEqual(self.smoke.main(args), 1 if error else 0)
                raw = output.read_text()
                self.assertEqual(len(raw.splitlines()), 1)
                self.assertNotIn(root, raw + stderr.getvalue())
                report = json.loads(raw)
                payload = json.loads(payload.read_text())
                self.assertEqual(report["windows"], {"version": "10.0", "build": 26100})
                self.assertEqual(report["status"], "fail" if error else "pass")
                if error:
                    self.assertIn(error, report["error"])
                    self.assertIn(error, stderr.getvalue())
                phases = report["phases"]
                if mode.startswith("wrong-"):
                    self.assertEqual({row["status"] for row in phases.values()}, {"not_run"})
                    self.assertEqual(payload["status"], "fail")
                    popen.assert_not_called()
                    continue
                self.assertEqual(payload["status"], "pass")
                self.assertEqual(report["installer_sha256"], hashlib.sha256(paths[3].read_bytes()).hexdigest())
                self.assertEqual(report["inventory_sha256"], hashlib.sha256(paths[1].read_bytes()).hexdigest())
                self.assertEqual(phases["fixture_preparation"], {"status": "pass"})
                self.assertEqual(phases["fixture_cleanup"], {"status": "pass"})
                startup_code = {"launch-error": "launch_failed", "early-exit": "early_exit",
                                "probe-error": "window_enumeration_failed", "no-window": "window_timeout",
                                "changing-window": "window_timeout"}.get(mode)
                if startup_code:
                    self.assertEqual(phases["startup"]["status"], "fail")
                    self.assertEqual(phases["startup"]["code"], startup_code)
                else:
                    self.assertEqual(phases["startup"], {"status": "pass"})
                if mode == "reap-error":
                    self.assertEqual(phases["child_reap"]["status"], "fail")
                    self.assertEqual(phases["child_reap"]["code"], "reap_failed")
                else:
                    self.assertEqual(phases["child_reap"], {"status": "not_run" if mode == "launch-error" else "pass"})
                popen.assert_called_once()
                self.assertFalse(work.exists())
                if mode == "launch-error":
                    child.wait.assert_not_called()
                else:
                    child.wait.assert_called_once_with(timeout=5)
                if mode in ("early-exit", "launch-error"):
                    child.kill.assert_not_called()
                else:
                    child.kill.assert_called_once_with()
                if mode in ("no-window", "changing-window"):
                    self.assertEqual(clock, 3)
                if mode == "success":
                    self.assertEqual(clock, 2.25)

    def test_startup_fixture_failures_preserve_each_phase_without_paths(self):
        temporary_directory = tempfile.TemporaryDirectory
        for mode in ("prepare", "partial-prepare", "cleanup", "startup-and-cleanup"):
            with temporary_directory() as root, self.subTest(mode=mode):
                install, inventory, result, setup = self.stage(root)
                args = argparse.Namespace(install_dir=install, inventory=inventory, result=result, setup=setup,
                                          payload_output=None, timeout_seconds=3, visible_seconds=2)
                prepare_error = OSError(f"private preparation path {root}")
                prepare_error.winerror = 5
                cleanup_error = OSError(f"private cleanup path {root}")
                cleanup_error.winerror = 32
                child = Mock(pid=313)
                child.poll.return_value = None
                work = None
                creating = mode in ("prepare", "partial-prepare")

                def fixture(**kwargs):
                    nonlocal work
                    if mode == "prepare":
                        raise prepare_error
                    directory = temporary_directory(dir=root, **kwargs)
                    work = Path(directory.name)

                    def cleanup():
                        if not creating:
                            child.wait.assert_called_once_with(timeout=5)
                        directory.cleanup()
                        if not creating:
                            raise cleanup_error

                    return argparse.Namespace(name=directory.name, cleanup=cleanup)

                write_text = Path.write_text

                def write(path, *args, **kwargs):
                    if mode == "partial-prepare" and path.name == "example.txt":
                        raise prepare_error
                    return write_text(path, *args, **kwargs)

                startup_error = (ValueError(f"private observation path {root}")
                                 if mode == "startup-and-cleanup" else None)
                with (patch.object(self.smoke, "windows_version", return_value={"version": "10.0", "build": 26100}),
                      patch.object(self.smoke.tempfile, "TemporaryDirectory", side_effect=fixture),
                      patch.object(Path, "write_text", write),
                      patch.object(self.smoke.subprocess, "Popen", return_value=child) as popen,
                      patch.object(self.smoke, "wait_for_window", side_effect=startup_error) as observe):
                    report = self.smoke.startup_record(args)

                self.assertEqual(report["status"], "fail")
                self.assertNotIn(root, report["error"])
                self.assertNotIn("private ", json.dumps(report))
                phases = report["phases"]
                prepare = {"status": "fail", "code": "fixture_prepare_failed",
                           "error": "could not prepare the GUI startup fixture (Win32 error 5)",
                           "os_error": {"kind": "win32", "code": 5}}
                cleanup = {"status": "fail", "code": "fixture_cleanup_failed",
                           "error": "could not remove the GUI startup fixture (Win32 error 32)",
                           "os_error": {"kind": "win32", "code": 32}}
                observation = {"status": "fail", "code": "window_observation_failed",
                               "error": "could not observe GUI startup"}
                passed, not_run = {"status": "pass"}, {"status": "not_run"}
                self.assertEqual(phases, {
                    "fixture_preparation": prepare if creating else passed,
                    "startup": not_run if creating else observation if startup_error else passed,
                    "child_reap": not_run if creating else passed,
                    "fixture_cleanup": not_run if mode == "prepare" else passed if creating else cleanup,
                })
                errors = [prepare] if creating else [observation, cleanup] if startup_error else [cleanup]
                self.assertEqual(report["error"], "; ".join(row["error"] for row in errors))
                if creating:
                    popen.assert_not_called()
                    observe.assert_not_called()
                    child.wait.assert_not_called()
                else:
                    observe.assert_called_once_with(child, 3, 2)
                    child.kill.assert_called_once_with()
                if work is not None:
                    self.assertFalse(work.exists())

    def test_win32_probe_filters_other_pids_and_non_visible_windows(self):
        # Numeric synthetic HWNDs exercise the real callback and ctypes signatures.
        import ctypes as ct
        user32, dwmapi = Mock(), Mock()

        def enumerate_windows(callback, data):
            return all(callback(hwnd, data) for hwnd in range(1, 8))

        def owner(hwnd, pid):
            pid._obj.value = 14 if hwnd == 2 else 13
            return 123

        def cloak(hwnd, attribute, output, size):
            self.assertEqual(attribute, 14)  # DWMWA_CLOAKED
            output._obj.value = int(hwnd == 6)
            return -1 if hwnd == 7 else 0

        user32.EnumWindows.side_effect = enumerate_windows
        user32.GetWindowThreadProcessId.side_effect = owner
        user32.IsWindowVisible.side_effect = lambda hwnd: hwnd != 3
        user32.IsIconic.side_effect = lambda hwnd: hwnd == 4
        user32.MonitorFromWindow.side_effect = lambda hwnd, flags: hwnd != 5
        dwmapi.DwmGetWindowAttribute.side_effect = cloak
        with (patch.object(ct, "windll", Mock(user32=user32, dwmapi=dwmapi), create=True),
              patch.object(ct, "WINFUNCTYPE", ct.CFUNCTYPE, create=True)):
            self.assertEqual(self.smoke.window_probe()(13), {1})

    def test_installer_hash_binding_fails_closed(self):
        for mode in ("setup", "result_hash", "invalid_hash", "result_bytes", "status", "entries", "renamed_setup"):
            with tempfile.TemporaryDirectory() as root, self.subTest(mode=mode):
                paths = self.stage(root)
                install, inventory_path, result_path, setup = paths
                result = json.loads(result_path.read_text())
                if mode == "setup":
                    setup.write_bytes(b"tampered setup bytes")
                elif mode == "renamed_setup":
                    setup = Path(root, "other-setup.exe")
                    setup.write_bytes(b"exact setup bytes")
                else:
                    if mode == "result_hash":
                        result["installer_sha256"] = "1" * 64
                    elif mode == "invalid_hash":
                        result["installer_sha256"] = "not-a-sha256"
                    elif mode == "result_bytes":
                        result["installer_bytes"] += 1
                    elif mode == "status":
                        result["status"] = "fail"
                    elif mode == "entries":
                        result["entries"].append("surprise.dll")
                    result_path.write_text(json.dumps(result), encoding="utf-8")
                with self.assertRaises(ValueError):
                    self.check((install, inventory_path, result_path, setup))

class Workflow(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.source = (ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")
        cls.jobs = dict(re.findall(r"^  ([\w-]+):\n(.*?)(?=^  [\w-]+:|\Z)",
                                  cls.source.split("jobs:\n", 1)[1], re.M | re.S))

    def test_manual_never_publishes_even_when_selected_ref_is_tag(self):
        # Assert the actual job-level guard, then exercise its event/ref truth table.
        expression = re.search(r"^    if: (.+)$", self.jobs["publish"], re.M).group(1)
        match = re.fullmatch(r"github.event_name == '([^']+)' && startsWith\(github.ref, '([^']+)'\)", expression)
        self.assertIsNotNone(match)
        event, prefix = match.groups()
        for actual_event, ref, expected in (("workflow_dispatch", "refs/tags/v0.4.0", False),
                                            ("workflow_dispatch", "refs/heads/dev", False),
                                            ("push", "refs/heads/main", False),
                                            ("push", "refs/tags/v0.4.0", True)):
            self.assertEqual(actual_event == event and ref.startswith(prefix), expected)
        self.assertIn("  workflow_dispatch:\n  push:", self.source)
        self.assertNotIn("source_ref", self.source)
        self.assertNotIn("inputs.", self.source)
        self.assertIn("ref: ${{ github.sha }}", self.jobs["release-preflight"])
        self.assertIn('echo "sha=$(git rev-parse HEAD)"', self.jobs["release-preflight"])
        self.assertIn("pattern: release-*", self.jobs["publish"])
        for platform in ("macos", "linux", "windows"):
            job = self.jobs["package-" + platform]
            self.assertIn("ref: ${{ needs.release-preflight.outputs.source_sha }}", job)
            self.assertIn("name: release-" + platform, job)
            self.assertIn("name: audit-" + platform, job)
            self.assertIn("python scripts/release-audit.py " + platform, job)
        self.assertEqual(self.source.count("contents: write"), 1)
        linux = self.jobs["package-linux"]
        package = linux.split("      - name: Package Linux AppDir with verified PDFium provenance\n", 1)[1].split(
            "      - name:", 1)[0]
        self.assertNotRegex(linux, r"(?m)^    if:")
        self.assertNotRegex(package, r"(?m)^        if:")
        self.assertIn('IRIS_VERIFY_PDFIUM_PROVENANCE: "1"', package)
        self.assertIn("GH_TOKEN: ${{ github.token }}", package)
        self.assertIn("run: ./scripts/package-linux-appdir.sh", package)
        self.assertEqual(self.source.count("GH_TOKEN:"), 1)
        self.assertNotIn("IRIS_PDFIUM_ATTESTATION_VERIFIED", self.source)
        self.assertNotIn("pdfium_attestation_verified", self.source)
        for limit in ("MAX_REPORT_BYTES", "MAX_METADATA_BYTES", "MAX_CARGO_PACKAGES"):
            self.assertIn("vars.IRIS_RELEASE_AUDIT_" + limit, self.source)

    def test_linux_installed_ffmpeg_audit_is_mapped_and_retained(self):
        mapping = json.loads((ROOT / "packaging/native-evidence/linux-mapping.json").read_text(
            encoding="utf-8"))
        self.assertIn({"path": "installed-ffmpeg-audit.json", "role": "evidence"},
                      mapping["staged_rules"])
        job = self.jobs["package-linux"]
        staged = job.split("      - name: Stage Linux audit evidence for retention\n", 1)[1].split(
            "      - name:", 1)[0]
        retained = job.split("      - name: Retain linux audit evidence\n", 1)[1].split(
            "\n  windows-product-assets:", 1)[0]
        self.assertIn("cp dist/linux/installed-ffmpeg-audit.json audit/linux-installed-ffmpeg.json", staged)
        self.assertIn("audit/linux-installed-ffmpeg.json", retained)
        self.assertNotIn("dist/linux/installed-ffmpeg-audit.json", retained)

    def test_windows_installer_smoke_binds_inventory_and_exact_setup(self):
        job = self.jobs["package-windows"]
        smoke = job.split("      - name: Smoke-test Windows installer\n", 1)[1].split("      - name:", 1)[0]
        self.assertIn("$exported.installer_sha256 -notmatch", smoke)
        self.assertIn("Get-FileHash -Algorithm SHA256 -LiteralPath $setup", smoke)
        self.assertIn('Join-Path $env:RUNNER_TEMP ("Iris-install-smoke-" + [guid]::NewGuid()', smoke)
        self.assertIn('Resolve-Path "dist/windows/Iris-windows-setup.exe"', smoke)
        self.assertIn('GetFolderPath($folder)', smoke)
        self.assertIn('throw "Windows startup smoke requires a clean runner profile"', smoke)
        self.assertIn("timeout-minutes: 5", smoke)
        self.assertNotIn("        if:", smoke)
        self.assertRegex(smoke, r"(?s)          try \{\n +\$install = Start-Process -FilePath \$setup .*?"
                               r"python scripts/windows-installed-smoke.py startup .*?"
                               r"if \(\$LASTEXITCODE -ne 0\) \{ throw .*?\n          \} finally \{")
        for token in ('--install-dir "$installDir"', '--inventory "verified/windows/product-inventory.json"',
                      '--result $resultPath', '--setup "$setup"', '--timeout-seconds 45 --visible-seconds 2',
                      '--payload-output audit/windows-installer-smoke.json',
                      '--output audit/windows-installer-startup.json'):
            self.assertIn(token, smoke)
        cleanup = smoke.split("          } finally {\n", 1)[1]
        self.assertIn('Get-Item -LiteralPath (Join-Path $installDir "unins000.exe")', cleanup)
        self.assertIn('Start-Process -FilePath $uninstaller.FullName -Wait', cleanup)
        self.assertIn('$uninstall.ExitCode -ne 0', cleanup)
        self.assertIn('Get-ChildItem -LiteralPath $installDir', cleanup)
        self.assertEqual(smoke.count('Remove-Item '), 1)
        self.assertIn('Remove-Item -LiteralPath $installDir', cleanup.split('} finally {', 1)[1])
        final_cleanup = cleanup.split("} finally {", 1)[1]
        self.assertLess(final_cleanup.index("Remove-Item -LiteralPath $installDir"),
                        final_cleanup.index("Temporary install target remains after cleanup"))
        preview = smoke.split("python scripts/windows-installed-smoke.py installed-preview", 1)
        self.assertEqual(len(preview), 2)
        order = (smoke.index("python scripts/windows-installed-smoke.py startup"),
                 smoke.index("python scripts/windows-installed-smoke.py installed-preview"),
                 smoke.index("} finally {"))
        self.assertEqual(order, tuple(sorted(order)))
        for token in ('--install-dir "$installDir"', '--inventory "verified/windows/product-inventory.json"',
                      '--result $resultPath', '--setup "$setup"',
                      '--helper "verified/windows-preview/preview_corpus_smoke.exe"',
                      '--corpus "verified/windows-preview/corpus"',
                      "--output audit/windows-installer-preview.json"):
            self.assertIn(token, preview[1])
        self.assertIn('if ($LASTEXITCODE -ne 0) { throw "Windows installed preview smoke failed" }',
                      preview[1])
        self.assertNotIn("cargo build", job)
        download = job.split("      - name: Download validated preview smoke assets\n", 1)[1].split(
            "      - name:", 1)[0]
        self.assertIn("uses: actions/download-artifact@", download)
        self.assertIn("name: windows-preview-smoke-assets\n          path: verified/windows-preview",
                      download)
        retained = job.split("      - name: Retain windows audit evidence\n", 1)[1]
        self.assertIn("if: ${{ !cancelled() }}", retained)
        self.assertIn("name: audit-windows", retained)
        self.assertIn("            audit/windows-installer-startup.json\n", retained)
        self.assertIn("            audit/windows-installer-preview.json\n", retained)
        # The ZIP, required notice and checksum gates stay in the same job.
        self.assertIn("ZIP entries differ from the verified product inventory", job)
        self.assertIn('@("Iris.exe", "pdfium.dll", "FFMPEG-NOTICE.md", "THIRD-PARTY-NOTICES.txt")', job)
        self.assertIn("checksum verification failed", job)

    def test_failed_pdfium_verification_cannot_be_written_as_verified(self):
        fetch = (ROOT / "scripts/fetch-pdfium-runtime.sh").read_text()
        self.assertIn("set -euo pipefail", fetch)
        self.assertIn("[[ -n ${GH_TOKEN:-} ]]", fetch)
        verify = fetch.index('"$gh_executable" attestation verify "$tarball" --repo "$pdfium_repo" --bundle "$bundle"')
        success = fetch.index("attestation_status=verified")
        metadata = fetch.index('cat > "$doc_dir/PROVENANCE.json"')
        self.assertLess(verify, success)
        self.assertLess(success, metadata)

    def test_tag_ancestry_and_version_checks_still_fail_closed(self):
        preflight = self.jobs["release-preflight"]
        def script(name):
            block = preflight.split("      - name: " + name + "\n", 1)[1].split("      - name:", 1)[0]
            self.assertIn("if: github.event_name == 'push'", block)
            return "\n".join(line[10:] for line in block.split("run: |\n", 1)[1].splitlines())
        ancestry = script("Verify tag commit belongs to main")
        version = script("Check tag matches crate version")
        with tempfile.TemporaryDirectory() as directory:
            def run(command, **env):
                return subprocess.run(command, cwd=directory, env=dict(os.environ, **env),
                                      stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode
            self.assertEqual(run(["git", "init", "-q"]), 0)
            self.assertEqual(run(["git", "-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "--allow-empty", "-qm", "base"]), 0)
            run(["git", "update-ref", "refs/remotes/origin/main", "HEAD"])
            self.assertEqual(run(["bash", "-eu", "-c", ancestry], GITHUB_SHA="HEAD"), 0)
            self.assertNotEqual(run(["bash", "-eu", "-c", ancestry], GITHUB_SHA="missing"), 0)
            Path(directory, "Cargo.toml").write_text('[workspace.package]\nversion = "0.4.0"\n\n[workspace]\n')
            self.assertEqual(run(["bash", "-eu", "-c", version], GITHUB_REF_NAME="v0.4.0"), 0)
            for ref in ("v0.4.1", "main", "v"):
                self.assertNotEqual(run(["bash", "-eu", "-c", version], GITHUB_REF_NAME=ref), 0)


if __name__ == "__main__":
    unittest.main()
