#!/usr/bin/env python3
"""Offline policy check only; never legal/compliance approval or a package builder.

LGPL is accepted without an external attestation only for dynamically linked or
dlopen native shared libraries, with a complete schema-2 closure, source/notice/
relinking evidence and no forbidden FFmpeg flags. Static/embedded native LGPL and
Cargo LGPL still require a scoped review entry; no external legal attestation is
required or available for the accepted case.
"""
import argparse
import json
import os
from pathlib import Path
import re
import shlex
import sys
import tomllib

from release_evidence import (OBLIGATIONS, ffmpeg_component, inventory, load_json, parse_json,
                              require, strings, text, validate_closure)

ROOT = Path(__file__).resolve().parent.parent
AUDIT_RECORD_KINDS = frozenset({
    "build", "cargo-graph", "cargo-metadata-command", "cargo-notices", "cargo-tree-command",
    "command", "file", "homebrew", "missing", "provenance-check",
    "provenance-match", "scope", "system-dependency", "windows-payload",
    "staged-file", "native-file", "native-closure",
})


def load_policy(path, max_bytes):
    policy = load_json(path, max_bytes)
    require(isinstance(policy, dict) and type(policy.get("schema")) is int
            and policy["schema"] == 1, "unsupported policy schema")
    for key in ("allowed_licenses", "blocked_licenses", "review_licenses",
                "required_cargo_flags", "required_pdfium_attestation", "ffmpeg_components", "forbidden_ffmpeg_flags"):
        require(strings(policy.get(key)), "invalid policy " + key)
    groups = [set(policy[key]) for key in ("allowed_licenses", "blocked_licenses", "review_licenses")]
    require(not any(groups[i] & groups[j] for i in range(3) for j in range(i)),
            "overlapping license decisions")
    require(isinstance(policy.get("allowed_with"), list) and all(
        strings(pair) and len(pair) == 2 and pair[0] in groups[0]
        for pair in policy["allowed_with"]), "invalid WITH policy")
    public_dedications = policy.get("cargo_public_dedication_licenses")
    require(strings(public_dedications) and len(public_dedications) == len(set(public_dedications))
            and set(public_dedications) <= groups[0],
            "invalid canonical public-dedication Cargo notice policy")
    aliases = policy.get("legacy_cargo_license_aliases")
    require(isinstance(aliases, dict), "invalid legacy Cargo license alias table")
    identifier = r"[A-Za-z0-9][A-Za-z0-9.+-]*"
    for source, target in aliases.items():
        operands = re.fullmatch(rf"({identifier}) */ *({identifier})", source)
        require(operands is not None and target == " OR ".join(operands.groups()),
                "invalid legacy Cargo license alias")
    require(isinstance(policy.get("lgpl_legal_approvals"), list), "invalid legal reviews")
    for review in policy["lgpl_legal_approvals"]:
        require(isinstance(review, dict) and set(review) == {"domain", "subject", "license", "review"}
                and all(text(value) for value in review.values())
                and review["domain"] in ("cargo", "ffmpeg", "native")
                and review["license"] in groups[2], "invalid scoped LGPL legal review")
    require(isinstance(policy.get("required_variants"), dict)
            and set(policy["required_variants"]) == {"linux", "macos", "windows"}
            and all(text(v) for v in policy["required_variants"].values()), "invalid variants")
    notice_paths = policy.get("required_notice_paths")
    require(isinstance(notice_paths, dict) and set(notice_paths) == set(policy["required_variants"])
            and all(text(path) and not path.startswith("/") and "\\" not in path
                    and all(part not in ("", ".", "..") for part in path.split("/"))
                    for path in notice_paths.values()), "invalid third-party notice paths")
    require(isinstance(policy.get("ffmpeg_license_names"), dict) and all(
        text(k) and v in groups[2] for k, v in policy["ffmpeg_license_names"].items()),
        "invalid FFmpeg license mapping")
    require(type(policy.get("require_complete_native_license_closure")) is bool,
            "invalid native closure policy")
    exceptions = policy.get("native_license_exceptions")
    require(isinstance(exceptions, list), "invalid native license exceptions")
    for row in exceptions:
        require(isinstance(row, dict) and set(row) == {"license", "name", "platform", "modes",
                                                    "artifact_scope", "system_package", "required_obligations"}
                and text(row["license"]) and re.fullmatch(
                    r"[A-Za-z0-9][A-Za-z0-9.+-]* WITH [A-Za-z0-9][A-Za-z0-9.+-]*", row["license"])
                and text(row["name"]) and "/" not in row["name"] and "\\" not in row["name"]
                and row["platform"] in policy["required_variants"]
                and row["artifact_scope"] == "external" and text(row["system_package"])
                and strings(row["required_obligations"])
                and len(row["required_obligations"]) == len(set(row["required_obligations"]))
                and set(row["required_obligations"]) <= set(OBLIGATIONS)
                and strings(row["modes"]) and row["modes"]
                and len(row["modes"]) == len(set(row["modes"]))
                and set(row["modes"]) <= {"static", "embedded", "dynamic", "dlopen"},
                "invalid scoped native license exception")
    exception_scopes = [(row["license"], row["name"], row["platform"], mode)
                        for row in exceptions for mode in row["modes"]]
    require(len(exception_scopes) == len(set(exception_scopes)),
            "overlapping native license exceptions")
    obligations = policy.get("native_required_obligations")
    require(isinstance(obligations, dict) and set(obligations) == {"allowed", "review"}
            and all(strings(v) and len(v) == len(set(v)) and set(v) <= set(OBLIGATIONS)
                    for v in obligations.values()), "invalid native obligations policy")
    return policy


def reviewed(policy, domain, subject, license_id):
    return any(row["domain"] == domain and row["subject"] == subject
               and row["license"] == license_id for row in policy["lgpl_legal_approvals"])


def spdx(expression, policy, subject):
    """Recursive descent: WITH binds atoms, then AND, then OR. Parse every branch."""
    require(text(expression), "missing third-party license metadata")
    expression = policy["legacy_cargo_license_aliases"].get(expression, expression)
    tokens = re.findall(r"[A-Za-z0-9][A-Za-z0-9.+-]*|[()]|\S", expression)
    position = 0
    known = set().union(*(policy[k] for k in ("allowed_licenses", "blocked_licenses", "review_licenses")))

    def take():
        nonlocal position
        require(position < len(tokens), "incomplete SPDX expression")
        token = tokens[position]
        position += 1
        return token

    def atom():
        token = take()
        if token == "(":
            value = either()
            require(take() == ")", "unbalanced SPDX parentheses")
            return value
        require(token in known, "unknown/unsupported SPDX identifier: " + token)
        value = token in policy["allowed_licenses"] or (
            token in policy["review_licenses"] and reviewed(policy, "cargo", subject, token))
        if position < len(tokens) and tokens[position] == "WITH":
            take()
            exception = take()
            require([token, exception] in policy["allowed_with"], "unsupported SPDX WITH pair")
        return value

    def both():
        value = atom()
        while position < len(tokens) and tokens[position] == "AND":
            take()
            right = atom()
            value = value and right
        return value

    def either():
        value = both()
        while position < len(tokens) and tokens[position] == "OR":
            take()
            right = both()
            value = value or right
        return value

    result = either()
    require(position == len(tokens), "invalid/unsupported SPDX syntax or unconfigured legacy Cargo slash form")
    return result


def workspace_packages():
    """Use the checked-out manifests, not an invented license or an iris-* prefix."""
    workspace = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]
    result = {}
    for member in workspace["members"]:
        package = tomllib.loads((ROOT / member / "Cargo.toml").read_text())["package"]
        result[package["name"]] = member
    return result


def cargo_graph(graph, policy, workspace):
    require(graph.get("status") == "captured" and graph.get("truncated") is False,
            "selected Cargo graph absent/partial/truncated")
    require(text(graph.get("target")) and strings(graph.get("cargo_flags")), "invalid Cargo selection")
    packages, edges = graph.get("packages"), graph.get("edges")
    require(isinstance(packages, list) and packages and isinstance(edges, list), "missing Cargo packages/edges")
    by_id = {}
    for package in packages:
        require(isinstance(package, dict), "invalid Cargo package")
        require(all(text(package.get(k)) for k in ("id", "name", "version", "source_kind")), "invalid package identity")
        pid = package["id"]
        require(pid not in by_id and "status" not in package, "duplicate/partial package")
        for key in ("features", "contexts", "target_kinds", "missing_metadata"):
            require(strings(package.get(key)), "missing/invalid package " + key)
        require(package["contexts"] and set(package["contexts"]) <= {"runtime", "build", "proc-macro"}
                and package["target_kinds"], "invalid package contexts/targets")
        require(all(key in package and (package[key] is None or text(package[key]))
                    for key in ("license", "license_file", "source")), "missing package metadata fields")
        source = package["source"]
        require((package["source_kind"] == "path" and source is None) or (
            package["source_kind"] == "registry-or-git" and text(source)
            and source.startswith(("registry+", "git+"))), "unknown package source")
        by_id[pid] = package
    root = graph.get("root")
    require(root in by_id and by_id[root]["name"] == "iris-ui-shell"
            and by_id[root]["source_kind"] == "path", "missing selected Cargo workspace root")
    contexts = {pid: set() for pid in by_id}
    contexts[root].add("runtime")
    outgoing = {pid: [] for pid in by_id}
    seen = set()
    for edge in edges:
        require(isinstance(edge, dict), "invalid Cargo edge")
        src, dst = edge.get("source"), edge.get("destination")
        require(src in by_id and dst in by_id and (src, dst) not in seen, "dangling/duplicate Cargo edge")
        seen.add((src, dst))
        kinds = edge.get("dependency_kinds")
        require(strings(kinds) and len(kinds) == len(set(kinds)) and set(kinds) in ({"normal"}, {"build"}, {"normal", "build"})
                and edge.get("dependency_kind") == (kinds[0] if len(kinds) == 1 else "ambiguous")
                and type(edge.get("proc_macro")) is bool
                and edge["proc_macro"] == ("proc-macro" in by_id[dst]["target_kinds"]), "invalid Cargo edge kinds")
        outgoing[src].append(edge)
    pending = [(root, "runtime")]
    for pid, usage in pending:
        for edge in outgoing[pid]:
            roles = {"proc-macro"} if edge["proc_macro"] else (
                ({"runtime" if usage == "runtime" else "build"} if "normal" in edge["dependency_kinds"] else set())
                | ({"build"} if "build" in edge["dependency_kinds"] else set()))
            dst = edge["destination"]
            for role in roles - contexts[dst]:
                contexts[dst].add(role)
                pending.append((dst, role))
    errors = []
    for pid, package in by_id.items():
        require(contexts[pid] and contexts[pid] == set(package["contexts"]), "unreachable package or inconsistent Cargo contexts")
        if "runtime" not in contexts[pid]:
            continue
        if package["source_kind"] == "path":
            member = workspace.get(package["name"])
            member_prefix = f"path+$WORKSPACE/{member}#" if member is not None else None
            package_spec = pid[len(member_prefix):] if member_prefix and pid.startswith(member_prefix) else None
            accepted_specs = {f'{package["name"]}@{package["version"]}'}
            if member is not None and member.rsplit("/", 1)[-1] == package["name"]:
                # Cargo omits the redundant package name when the path leaf already names it.
                accepted_specs.add(package["version"])
            require(package_spec in accepted_specs,
                    "path package not established as an Iris workspace member: "
                    + package["name"] + " (" + pid + ")")
            continue
        try:
            require(spdx(package["license"], policy, pid), "runtime license blocked or LGPL legal review pending")
        except ValueError as error:
            errors.append(package["name"] + ": " + str(error))
    return errors


def probe_paths(records):
    """FFmpeg library paths named by a structurally well-formed probe command.

    Recognizes both POSIX libav*.so and Windows av*-<version>.dll targets.
    native() performs the full exact-binding, license-name and forbidden-flag
    validation of every probe; this only enumerates probe targets so validate()
    can bind them to closure components. It cannot create a false pass: any probe
    that fails native()'s checks is already reported as an error.
    """
    paths = set()
    for row in records:
        argv = row.get("argv")
        if (row["kind"] == "command" and isinstance(argv, list) and len(argv) == 4
                and argv[2] == "probe-library" and isinstance(argv[3], str)
                and ffmpeg_component(argv[3]) is not None):
            paths.add(argv[3])
    return paths


def native(records, policy):
    """Bind FFmpeg probes to inventoried bytes; no LGPL attestation is required.

    Acceptance rests on the exact library/hash binding, a mapped license name and
    no forbidden flags here, plus the complete schema-2 closure enforced by
    validate(), which checks dynamic/dlopen mode and the notice/source/relinking
    obligations. Cargo LGPL remains gated by its scoped review entry in spdx().
    """
    errors = []
    files = {row.get("path"): row for row in records if row["kind"] == "file"}
    probes = {}
    for row in records:
        argv = row.get("argv", [])
        if row["kind"] != "command" or "probe-library" not in argv:
            continue
        try:
            require(len(argv) == 4 and argv[2] == "probe-library" and argv[1].replace("\\", "/").endswith("/release-audit.py")
                    and type(row.get("status")) is int and row["status"] == 0 and row.get("truncated") is False, "failed/invalid exact-library probe")
            result = parse_json(row.get("text", ""))
            path = argv[3]
            require(isinstance(result, dict) and result.get("library") == path and path in files
                    and re.fullmatch(r"[0-9a-f]{64}", files[path].get("sha256", "")), "probe lacks exact file/hash binding")
            component = ffmpeg_component(path)
            require(component is not None and path not in probes, "unknown/duplicate exact library")
            probes[path] = component
            components = {key.rsplit("_", 1)[0] for key in result
                          if key.endswith(("_configuration", "_license"))} | {component}
            for prefix in components:
                configuration, license_name = result.get(prefix + "_configuration"), result.get(prefix + "_license")
                require(text(configuration) and text(license_name), "absent native license/configuration evidence")
                flags = {token.split("=", 1)[0] for token in shlex.split(configuration)}
                require(not flags.intersection(policy["forbidden_ffmpeg_flags"]), "forbidden FFmpeg GPL/version3/nonfree flags")
                require(policy["ffmpeg_license_names"].get(license_name) is not None,
                        "unknown/blocked native FFmpeg license")
        except (ValueError, TypeError) as error:
            errors.append("FFmpeg: " + str(error))
    expected = {path for path in files if isinstance(path, str) and ffmpeg_component(path) is not None}
    if expected - probes.keys() or set(policy["ffmpeg_components"]) - set(probes.values()):
        errors.append("FFmpeg: absent exact-library native license/configuration evidence")
    return errors


def cargo_notices(record, graph, policy, platform):
    """Bind target-specific generated notices to every linked external Rust package."""
    errors = []
    try:
        require(type(record.get("manifest_schema")) is int and record["manifest_schema"] == 1,
                "unsupported third-party notice manifest")
        require(record.get("target") == graph.get("target"),
                "third-party notices target differs from selected Cargo graph")
        artifact = record.get("artifact")
        require(isinstance(artifact, dict) and set(artifact) == {"path", "sha256", "bytes"}
                and artifact.get("path") == "dist/" + platform + "/" + policy["required_notice_paths"][platform]
                and isinstance(artifact.get("sha256"), str)
                and re.fullmatch(r"[0-9a-f]{64}", artifact["sha256"]) is not None
                and type(artifact.get("bytes")) is int and artifact["bytes"] > 0,
                "third-party notice artifact is missing or not staged at the user-readable package path")
        require(isinstance(record.get("manifest_sha256"), str)
                and re.fullmatch(r"[0-9a-f]{64}", record["manifest_sha256"]) is not None,
                "third-party notice manifest digest is missing")
        graph_packages = {package["id"]: package for package in graph["packages"]}
        expected = {package_id for package_id, package in graph_packages.items()
                    if package.get("source_kind") == "registry-or-git" and "runtime" in package.get("contexts", [])}
        packages = record.get("packages")
        require(isinstance(packages, list) and packages, "third-party notices have no Cargo packages")
        package_by_id = {}
        for package in packages:
            require(isinstance(package, dict)
                    and set(package) == {"id", "name", "version", "declared_license", "license_ids"}
                    and text(package.get("id")) and text(package.get("name"))
                    and text(package.get("version")) and text(package.get("declared_license"))
                    and strings(package.get("license_ids"))
                    and package["license_ids"] and len(package["license_ids"]) == len(set(package["license_ids"])),
                    "invalid Cargo dependency notice identity/license evidence")
            require(package["id"] not in package_by_id, "duplicate Cargo dependency notice identity")
            package_by_id[package["id"]] = package
            source = graph_packages.get(package["id"])
            require(source is not None and source.get("name") == package["name"]
                    and source.get("version") == package["version"],
                    "Cargo dependency notice does not match selected graph package")
        require(set(package_by_id) == expected,
                "third-party notices do not exactly cover linked runtime Cargo dependencies")

        license_texts = record.get("license_texts")
        require(isinstance(license_texts, list) and license_texts,
                "third-party notices have no resolved license text evidence")
        license_packages = {package_id: set() for package_id in expected}
        seen_texts = set()
        known = set().union(*(set(policy[key]) for key in
                              ("allowed_licenses", "review_licenses", "blocked_licenses")))
        allowed_with = {f"{base} WITH {exception}" for base, exception in policy["allowed_with"]}
        for license_text in license_texts:
            require(isinstance(license_text, dict)
                    and set(license_text) == {"id", "sha256", "source_sha256", "source_kind", "package_ids"}
                    and text(license_text.get("id"))
                    and isinstance(license_text.get("sha256"), str)
                    and re.fullmatch(r"[0-9a-f]{64}", license_text["sha256"]) is not None
                    and isinstance(license_text.get("source_sha256"), str)
                    and re.fullmatch(r"[0-9a-f]{64}", license_text["source_sha256"]) is not None
                    and license_text.get("source_kind") in
                    ("package-file", "pinned-local", "canonical-public-dedication")
                    and strings(license_text.get("package_ids")) and license_text["package_ids"]
                    and len(license_text["package_ids"]) == len(set(license_text["package_ids"])),
                    "invalid resolved Cargo license text evidence")
            if license_text["source_kind"] in ("package-file", "pinned-local", "canonical-public-dedication"):
                require(license_text["source_sha256"] == license_text["sha256"],
                        "Cargo license text is not bound to its package, pinned local, or canonical source bytes")
            key = (license_text["id"], license_text["sha256"])
            require(key not in seen_texts, "duplicate resolved Cargo license text")
            seen_texts.add(key)
            require(license_text["id"] in known or license_text["id"] in allowed_with,
                    "unsupported resolved Cargo license identifier: " + license_text["id"])
            if license_text["source_kind"] == "canonical-public-dedication":
                require(license_text["id"] in policy["cargo_public_dedication_licenses"]
                        and all(package_id in package_by_id
                                and package_by_id[package_id]["declared_license"] == license_text["id"]
                                for package_id in license_text["package_ids"]),
                        "canonical license text is not an exact public-dedication declaration")
            for package_id in license_text["package_ids"]:
                require(package_id in expected, "license text is attributed outside the runtime Cargo graph")
                license_packages[package_id].add(license_text["id"])
        crate_config = load_json(ROOT / "packaging/third-party-notices/crates.json", 65536)
        require(isinstance(crate_config, dict) and crate_config.get("schema") == 3
                and all(isinstance(crate_config.get(key), list)
                        for key in ("clarifications", "public_dedications", "unresolved")),
                "invalid Cargo license resolution policy")
        configured = [row for row in crate_config["clarifications"]
                      if record.get("target") in row.get("targets", [])]
        public_configured = [row for row in crate_config["public_dedications"]
                             if record.get("target") in row.get("targets", [])]
        clarifications = record.get("clarifications")
        require(isinstance(clarifications, list) and len(clarifications) == len(configured),
                "Cargo license clarification evidence differs from configured resolutions")
        configured_by_name = {(row["package"], row["version"]): row for row in configured}
        seen_clarifications = set()
        for clarification in clarifications:
            require(isinstance(clarification, dict) and set(clarification) == {
                "package_id", "name", "version", "declared_expression", "license_id", "repository",
                "package_commit", "registry_checksum", "source_commit", "file", "sha256", "source_note",
                "source_kind", "package_file"
            } and (clarification.get("name"), clarification.get("version")) in configured_by_name,
                "invalid clarified Cargo dependency evidence")
            source = configured_by_name[(clarification["name"], clarification["version"])]
            key = (clarification["name"], clarification["version"])
            require(key not in seen_clarifications, "duplicate clarified Cargo dependency")
            seen_clarifications.add(key)
            require(clarification["package_id"] in package_by_id
                    and package_by_id[clarification["package_id"]]["name"] == clarification["name"]
                    and package_by_id[clarification["package_id"]]["version"] == clarification["version"]
                    and clarification["declared_expression"] == source["declared_expression"]
                    and clarification["license_id"] == source["license_id"]
                    and clarification["repository"] == source["repository"]
                    and clarification["package_commit"] == source["package_commit"]
                    and clarification["registry_checksum"] == source["registry_checksum"]
                    and clarification["source_commit"] == source["source_commit"]
                    and clarification["file"] == source["file"]
                    and clarification["sha256"] == source["sha256"]
                    and clarification["source_note"] == source["source_note"]
                    and clarification["source_kind"] == source["source_kind"]
                    and clarification["package_file"] == source["package_file"]
                    and clarification["license_id"] in package_by_id[clarification["package_id"]]["license_ids"],
                    "Cargo clarification differs from its pinned package/local source or resolved package")
            if feature := source.get("required_feature"):
                require(feature in graph_packages[clarification["package_id"]]["features"],
                        f"{source['package']} clarification requires feature {feature}")
            for digest in (source["sha256"], source.get("inherited_sha256")):
                if digest is not None:
                    require(any(
                        license_text["id"] == clarification["license_id"]
                        and clarification["package_id"] in license_text["package_ids"]
                        and license_text["sha256"] == digest
                        for license_text in license_texts
                    ), "Cargo clarification has no matching hash-bound license text")

        public_dedications = record.get("public_dedications")
        require(isinstance(public_dedications, list) and len(public_dedications) == len(public_configured),
                "Cargo public-dedication evidence differs from configured resolutions")
        public_by_name = {(row["package"], row["version"]): row for row in public_configured}
        seen_public = set()
        for dedication in public_dedications:
            require(isinstance(dedication, dict) and set(dedication) == {
                "package_id", "name", "version", "declared_expression", "license_id", "repository",
                "package_commit", "registry_checksum"
            } and (dedication.get("name"), dedication.get("version")) in public_by_name,
                "invalid Cargo public-dedication evidence")
            source = public_by_name[(dedication["name"], dedication["version"])]
            key = (dedication["name"], dedication["version"])
            require(key not in seen_public, "duplicate Cargo public-dedication resolution")
            seen_public.add(key)
            require(dedication["package_id"] in package_by_id
                    and package_by_id[dedication["package_id"]]["name"] == dedication["name"]
                    and package_by_id[dedication["package_id"]]["version"] == dedication["version"]
                    and dedication["declared_expression"] == source["declared_expression"]
                    and dedication["license_id"] == source["license_id"]
                    and dedication["repository"] == source["repository"]
                    and dedication["package_commit"] == source["package_commit"]
                    and dedication["registry_checksum"] == source["registry_checksum"]
                    and package_by_id[dedication["package_id"]]["declared_license"] == dedication["license_id"],
                    "Cargo public-dedication evidence differs from its exact package declaration")
            require(any(
                license_text["id"] == dedication["license_id"]
                and dedication["package_id"] in license_text["package_ids"]
                and license_text["source_kind"] == "canonical-public-dedication"
                for license_text in license_texts
            ), "Cargo public-dedication resolution has no canonical license text")
        expected_public_ids = {row["package_id"] for row in public_dedications}
        actual_public_ids = {package_id for license_text in license_texts
                             if license_text["source_kind"] == "canonical-public-dedication"
                             for package_id in license_text["package_ids"]}
        require(actual_public_ids == expected_public_ids,
                "canonical public-dedication text is not exactly bound to configured packages")

        for package_id, package in package_by_id.items():
            require(set(package["license_ids"]) == license_packages[package_id],
                    "Cargo package license text attribution is incomplete")
            raw_expression = graph_packages[package_id].get("license") or ""
            expression = policy["legacy_cargo_license_aliases"].get(raw_expression, raw_expression)
            require(package["declared_license"] == " ".join(expression.split()),
                    f"Cargo notice package declaration differs from resolved metadata: {package['name']} {package['version']}")
            identifiers = set(re.findall(r"[A-Za-z0-9][A-Za-z0-9.+-]*", expression))
            for license_id in package["license_ids"]:
                if " WITH " in license_id:
                    base, exception = license_id.split(" WITH ", 1)
                    matches = (license_id in allowed_with and base in identifiers and exception in identifiers)
                else:
                    matches = license_id in identifiers
                require(matches, "resolved license text does not match Cargo package license metadata")

        notices = record.get("package_notices")
        require(isinstance(notices, list), "invalid package-provided NOTICE evidence")
        required = {}
        for package_id, package in package_by_id.items():
            pin = policy["cargo_embedded_notices"].get(package["name"])
            if pin is not None:
                require(package["version"] == pin["version"] and pin["files"],
                        "unreviewed embedded Cargo notices for " + package["name"])
                for name, digest in pin["files"].items():
                    required[package_id, name] = digest
        notice_keys = set()
        for notice in notices:
            require(isinstance(notice, dict)
                    and set(notice) == {"package_id", "name", "version", "file", "sha256"}
                    and notice.get("package_id") in package_by_id
                    and notice.get("name") == package_by_id[notice["package_id"]]["name"]
                    and notice.get("version") == package_by_id[notice["package_id"]]["version"]
                    and text(notice.get("file")) and "\\" not in notice["file"]
                    and ("/" not in notice["file"] or (notice["package_id"], notice["file"]) in required)
                    and isinstance(notice.get("sha256"), str)
                    and re.fullmatch(r"[0-9a-f]{64}", notice["sha256"]) is not None,
                    "invalid package-provided NOTICE evidence")
            key = (notice["package_id"], notice["file"])
            require(key not in notice_keys, "duplicate package-provided NOTICE evidence")
            notice_keys.add(key)
            if key in required:
                require(notice["sha256"] == required[key], "changed embedded Cargo notice")
        require(required.keys() <= notice_keys, "missing embedded Cargo notice")

        asset_config = load_json(ROOT / "packaging/third-party-notices/assets.json", 65536)
        require(isinstance(asset_config, dict) and asset_config.get("schema") == 1
                and isinstance(asset_config.get("assets"), list), "invalid bundled asset notice policy")
        expected_assets = [dict(name=row["name"], file=row["file"], sha256=row["sha256"])
                           for row in asset_config["assets"]]
        assets = record.get("manual_assets")
        require(isinstance(assets, list) and assets == expected_assets,
                "manual third-party notices differ from the pinned non-Cargo asset set")
    except (OSError, KeyError, TypeError, ValueError) as error:
        errors.append("Cargo notices: " + str(error))
    return errors



def validate(report, policy, workspace):
    require(isinstance(report, dict) and type(report.get("schema")) is int and report["schema"] in (1, 2),
            "unsupported audit schema")
    platform = report.get("platform")
    require(platform in policy["required_variants"], "unknown audit platform")
    require(type(report.get("omitted_records")) is int and report["omitted_records"] == 0, "omitted audit records")
    limits = report.get("limits")
    require(isinstance(limits, dict) and limits.get("platform") == platform and all(
        type(limits.get(key)) is int and limits[key] > 0 for key in (
            "max_report_bytes", "max_command_bytes", "max_text_file_bytes", "max_metadata_bytes",
            "max_cargo_packages", "max_native_files", "command_seconds")), "invalid/missing audit limits")
    records = report.get("records")
    require(isinstance(records, list) and records and all(
        isinstance(row, dict) and text(row.get("kind")) and row["kind"] in AUDIT_RECORD_KINDS
        for row in records), "invalid/unknown audit record kind")
    inventory(records, "file")
    for row in records:
        for key in ("truncated", "stderr_truncated"):
            require(key not in row or row[key] is False, "truncated/invalid audit evidence")
        require(row["kind"] != "missing", "audit has missing evidence")
        if row["kind"] == "command":
            require(strings(row.get("argv")) and row["argv"] and "status" in row
                    and isinstance(row.get("text"), str) and row.get("truncated") is False,
                    "invalid command evidence")
        elif row["kind"] == "file" and "text" in row:
            require(isinstance(row["text"], str) and row.get("truncated") is False
                    and row["bytes"] <= limits["max_text_file_bytes"], "invalid text-file evidence")
    def one(kind):
        rows = [row for row in records if row["kind"] == kind]
        require(len(rows) == 1, "missing/duplicate " + kind)
        return rows[0]
    graph, build = one("cargo-graph"), one("build")
    errors = []
    variant = policy["required_variants"][platform]
    if (build.get("variant") != variant or graph.get("variant") != variant
            or graph.get("cargo_flags") != policy["required_cargo_flags"]
            or build.get("cargo_flags", policy["required_cargo_flags"]) != policy["required_cargo_flags"]):
        errors.append(platform + ": required build/graph variant " + variant)
    for kind in ("cargo-metadata-command", "cargo-tree-command"):
        command = one(kind)
        require(type(command.get("status")) is int and command["status"] == 0
                and command.get("truncated") is False and command.get("stderr_truncated") is False,
                "incomplete " + kind)
    errors.extend(cargo_graph(graph, policy, workspace))
    errors.extend(cargo_notices(one("cargo-notices"), graph, policy, platform))
    if platform in policy["required_pdfium_attestation"]:
        rows = [row for row in records if row["kind"] == "provenance-check" and row.get("subject") == "PDFium"]
        if len(rows) != 1 or rows[0].get("attestation_verified") is not True:
            errors.append("Linux PDFium: verified provenance-check attestation required")
    errors.extend(native(records, policy))
    closures = [row for row in records if row["kind"] == "native-closure"]
    if policy["require_complete_native_license_closure"] and report["schema"] == 1 and not closures:
        errors.append("schema 1 cannot establish complete native license closure without schema-2 evidence")
        return errors
    if policy["require_complete_native_license_closure"] or closures:
        require(report["schema"] == 2 and len(closures) == 1,
                "complete native license closure requires one schema-2 evidence record")
        require(type(limits.get("max_native_components")) is int and limits["max_native_components"] > 0,
                "invalid native component bound")
        components = validate_closure(closures[0].get("evidence"), records,
                                      limits["max_native_files"], limits["max_native_components"])
        staged, native_files = inventory(records, "staged-file"), inventory(records, "native-file")
        for component in components:
            license_id = component["license"]["id"]
            disposition = component["license"]["disposition"]
            group = "allowed_licenses" if disposition == "allowed" else "review_licenses"
            artifact = component["artifact"]
            # OS runtime exceptions never cover shipped files or ambiguous package ownership.
            system_owners = [owner for owner in records
                             if owner["kind"] == "system-dependency" and owner.get("path") == artifact["path"]]
            exception = next((row for row in policy["native_license_exceptions"]
                if disposition == "allowed" and row["license"] == license_id
                and row["name"] == component["name"] == artifact["path"].rsplit("/", 1)[-1]
                and row["platform"] == platform and component["mode"] in row["modes"]
                and row["artifact_scope"] == "external" and artifact["path"] not in staged
                and native_files.get(artifact["path"]) == artifact["sha256"]
                and len(system_owners) == 1 and system_owners[0].get("platform") == platform
                and system_owners[0].get("sha256") == artifact["sha256"]
                and system_owners[0].get("package") == row["system_package"]
                and isinstance(system_owners[0].get("owner"), str) and re.fullmatch(
                    re.escape(row["system_package"]) + r"(?::[a-z0-9][a-z0-9-]*)?", system_owners[0]["owner"])), None)
            require(license_id in policy[group] or exception is not None,
                    "blocked/unknown native license or mismatched disposition")
            # LGPL is accepted without an external attestation only when contamination
            # is plainly absent (dynamic/dlopen); the closure and obligations checked
            # here and in validate_closure() supply the acceptance evidence. Static or
            # embedded LGPL still needs a scoped native review entry, which itself is
            # never an attestation produced by this tool.
            if disposition == "review" and component["mode"] not in ("dynamic", "dlopen"):
                subject = (artifact["path"] + "#sha256=" + artifact["sha256"]
                           + "#component=" + component["id"])
                require(reviewed(policy, "native", subject, license_id),
                        "native LGPL legal review pending for static/embedded linkage")
            required = (exception["required_obligations"] if exception is not None
                        else policy["native_required_obligations"][disposition])
            require(all(component["obligations"][key]["status"] == "provided" for key in required),
                    "required native notice/source/relinking evidence absent")
        # Bind the relaxation's acceptance basis to actual closure evidence: every
        # probed FFmpeg library and every shipped native file must be represented by
        # a component, whose mode/disposition/obligations the loop above already
        # validates. Without this binding, a report could probe LGPL FFmpeg yet drop
        # its components, relabel them as an allowed license to skip source/relinking
        # obligations, or ship an entirely unlisted native file and still pass.
        covered = {component["artifact"]["path"] for component in components}
        for path in probe_paths(records):
            require(path in covered, "probed FFmpeg library absent from license closure")
            # A probed library is asserted LGPL by native(); its covering closure
            # component must carry a review license and review disposition so the
            # full notice/source/relinking obligations (or a scoped static review)
            # are enforced by the per-component loop above.
            require(any(c["artifact"]["path"] == path and c["license"]["disposition"] == "review"
                        and c["license"]["id"] in policy["review_licenses"] for c in components),
                    "probed FFmpeg library lacks a matching LGPL closure component")
        require(set(native_files) <= covered, "shipped native file absent from license closure")
    return errors


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--policy", type=Path, default=ROOT / "scripts/release-policy.json")
    parser.add_argument("--max-report-bytes", type=int,
                        default=os.environ.get("IRIS_RELEASE_AUDIT_MAX_REPORT_BYTES", "2097152"))
    parser.add_argument("--max-policy-bytes", type=int,
                        default=os.environ.get("IRIS_RELEASE_POLICY_MAX_BYTES", "65536"))
    parser.add_argument("reports", type=Path, nargs=3, help="one report for each release platform")
    args = parser.parse_args()
    if min(args.max_report_bytes, args.max_policy_bytes) < 1:
        parser.error("byte limits must be positive")
    errors = []
    try:
        policy, workspace = load_policy(args.policy, args.max_policy_bytes), workspace_packages()
        platforms = []
        for path in args.reports:
            try:
                report = load_json(path, args.max_report_bytes)
                errors.extend(f"{path.name}: {error}" for error in validate(report, policy, workspace))
                platforms.append(report["platform"])
            except (OSError, ValueError, TypeError, KeyError, RecursionError) as error:
                errors.append(f"{path.name}: invalid/incomplete report: {error}")
        require(sorted(platforms) == sorted(policy["required_variants"]), "exactly one valid report for each release platform required")
    except (OSError, ValueError, TypeError, KeyError, RecursionError) as error:
        errors.append(str(error))
    print("policy check only — not legal/compliance approval: " + ("BLOCKED" if errors else "PASS"))
    for error in errors:
        print("- " + error)
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
