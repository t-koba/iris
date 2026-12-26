#!/usr/bin/env python3
"""Generate target-specific Rust dependency notices and bundled font notices."""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import subprocess
import sys
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]
POLICY = ROOT / "scripts/release-policy.json"
ASSET_CONFIG = ROOT / "packaging/third-party-notices/assets.json"
CRATE_CONFIG = ROOT / "packaging/third-party-notices/crates.json"
MANIFEST = ROOT / "crates/ui-shell/Cargo.toml"
MAX_CARGO_ABOUT_BYTES = 32 * 1024 * 1024
NOTICE_NAMES = frozenset(("NOTICE", "COPYRIGHT", "CREDITS"))
FONT_NOTICES = tuple(
    (row["name"], row["file"], row["source"], row["sha256"])
    for row in json.loads(ASSET_CONFIG.read_text(encoding="utf-8"))["assets"]
)


def require(condition: bool, message: str) -> None:
    if not condition:
        raise ValueError(message)


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def accepted_licenses() -> list[str]:
    policy = json.loads(POLICY.read_text(encoding="utf-8"))
    values = [license_id for key in ("allowed_licenses", "review_licenses")
              for license_id in policy[key]
              # cargo-about's SPDX parser rejects the legacy trailing-plus syntax;
              # equivalent canonical -or-later identifiers remain in policy.
              if not re.fullmatch(r"(?:GPL|AGPL|LGPL)-[0-9]+(?:\.[0-9]+)?\+", license_id)]
    values.extend(f"{license_id} WITH {exception}"
                  for license_id, exception in policy["allowed_with"])
    return list(dict.fromkeys(values))


def load_crate_config() -> dict:
    config = json.loads(CRATE_CONFIG.read_text(encoding="utf-8"))
    require(isinstance(config, dict) and config.get("schema") == 2
            and all(isinstance(config.get(key), list)
                    for key in ("clarifications", "public_dedications", "unresolved")),
            "invalid Cargo license resolution policy")
    targets = {"x86_64-unknown-linux-gnu", "aarch64-apple-darwin", "x86_64-pc-windows-msvc"}
    policy = json.loads(POLICY.read_text(encoding="utf-8"))
    seen = set()
    accepted = set(accepted_licenses())
    require(isinstance(policy.get("cargo_public_dedication_licenses"), list),
            "invalid public-dedication license policy")
    for row in config["clarifications"]:
        require(isinstance(row, dict) and set(row) - {"inherited_sha256"} == {
            "package", "version", "targets", "repository", "package_commit", "registry_checksum",
            "source_commit", "file", "sha256", "license_id", "declared_expression", "source_note"
        }, "invalid pinned Cargo license clarification")
        require(all(isinstance(row[key], str) and row[key].strip()
                    for key in ("package", "version", "repository", "registry_checksum", "source_commit",
                                "file", "sha256", "license_id", "declared_expression"))
                and isinstance(row["source_note"], str), "incomplete Cargo license clarification")
        require(row["package_commit"] is None or isinstance(row["package_commit"], str),
                "invalid Cargo package commit")
        require(isinstance(row["targets"], list) and row["targets"]
                and len(row["targets"]) == len(set(row["targets"]))
                and set(row["targets"]) <= targets, "invalid Cargo clarification target set")
        require(row["license_id"] in accepted, "unapproved Cargo clarification license")
        require((row["package_commit"] is None or re.fullmatch(r"[0-9a-f]{40}", row["package_commit"]))
                and re.fullmatch(r"[0-9a-f]{40}", row["source_commit"])
                and re.fullmatch(r"[0-9a-f]{64}", row["registry_checksum"])
                and re.fullmatch(r"[0-9a-f]{64}", row["sha256"]),
                "invalid Cargo clarification source pin")
        require(row["repository"].startswith("https://github.com/"),
                "Cargo clarification repository is not an HTTPS GitHub source")
        if "inherited_sha256" in row:
            digest = row["inherited_sha256"]
            require(isinstance(digest, str) and re.fullmatch(r"[0-9a-f]{64}", digest)
                    and digest != row["sha256"] and row["source_note"].strip(),
                    "invalid inherited Cargo notice pin")
        safe_artifact_path(row["file"])
        require(row["package_commit"] == row["source_commit"] or row["source_note"].strip(),
                "alternate upstream license source has no recorded basis")
        key = (row["package"], row["version"])
        require(key not in seen, "duplicate Cargo license clarification")
        seen.add(key)
    public_licenses = set(policy.get("cargo_public_dedication_licenses", []))
    for row in config["public_dedications"]:
        require(isinstance(row, dict) and set(row) == {
            "package", "version", "targets", "repository", "package_commit", "registry_checksum",
            "license_id", "declared_expression"
        } and all(isinstance(row[key], str) and row[key].strip()
                  for key in ("package", "version", "repository", "registry_checksum", "license_id", "declared_expression"))
                and (row["package_commit"] is None or isinstance(row["package_commit"], str))
                and isinstance(row["targets"], list) and row["targets"]
                and len(row["targets"]) == len(set(row["targets"]))
                and set(row["targets"]) <= targets
                and row["license_id"] in public_licenses
                and row["declared_expression"] == row["license_id"]
                and (row["package_commit"] is None or re.fullmatch(r"[0-9a-f]{40}", row["package_commit"]))
                and re.fullmatch(r"[0-9a-f]{64}", row["registry_checksum"])
                and row["repository"].startswith("https://github.com/"),
                "invalid canonical public-dedication resolution")
        key = (row["package"], row["version"])
        require(key not in seen, "duplicate Cargo license resolution")
        seen.add(key)
    for row in config["unresolved"]:
        require(isinstance(row, dict) and set(row) == {
            "package", "version", "targets", "repository", "package_commit", "registry_checksum",
            "license_id", "declared_expression", "reason"
        } and all(isinstance(row[key], str) and row[key].strip()
                  for key in ("package", "version", "repository", "registry_checksum", "license_id",
                              "declared_expression", "reason"))
                and isinstance(row["package_commit"], str)
                and re.fullmatch(r"[0-9a-f]{40}", row["package_commit"])
                and re.fullmatch(r"[0-9a-f]{64}", row["registry_checksum"])
                and isinstance(row["targets"], list) and row["targets"]
                and len(row["targets"]) == len(set(row["targets"]))
                and set(row["targets"]) <= targets,
                "invalid unresolved Cargo license resolution")
        key = (row["package"], row["version"])
        require(key not in seen, "duplicate Cargo license resolution")
        seen.add(key)
    return config


def cargo_lock_checksums() -> dict[tuple[str, str], str]:
    try:
        lock = tomllib.loads((ROOT / "Cargo.lock").read_text(encoding="utf-8"))
    except (OSError, tomllib.TOMLDecodeError) as error:
        raise ValueError("Cargo.lock registry checksums are unavailable") from error
    result = {}
    for package in lock.get("package", []):
        if not package.get("source", "").startswith("registry+"):
            continue
        key = (package.get("name"), package.get("version"))
        checksum = package.get("checksum")
        require(isinstance(checksum, str) and re.fullmatch(r"[0-9a-f]{64}", checksum),
                "invalid Cargo.lock registry checksum")
        require(key not in result or result[key] == checksum, "ambiguous Cargo.lock registry checksum")
        result[key] = checksum
    return result


def verify_resolution_package(row: dict, catalog: dict,
                              checksums: dict[tuple[str, str], str]) -> dict:
    matches = [package for package in catalog.get("packages", [])
               if package.get("name") == row["package"] and package.get("version") == row["version"]]
    require(len(matches) == 1,
            f"Cargo license resolution package is absent or ambiguous: {row['package']} {row['version']}")
    package = matches[0]
    require(package.get("repository") == row["repository"],
            f"Cargo license resolution repository changed: {row['package']} {row['version']}")
    policy = json.loads(POLICY.read_text(encoding="utf-8"))
    expression = policy["legacy_cargo_license_aliases"].get(package.get("license") or "",
                                                              package.get("license") or "")
    require(row["declared_expression"] == expression
            and row["license_id"] in re.findall(r"[A-Za-z0-9][A-Za-z0-9.+-]*", expression),
            f"Cargo license resolution differs from package declaration: {row['package']} {row['version']}")
    checksum = checksums.get((row["package"], row["version"]))
    require(checksum == row["registry_checksum"],
            f"Cargo.lock checksum changed for {row['package']} {row['version']}")
    root = package_root(package)
    require(root.is_dir() and not root.is_symlink(),
            f"Cargo license resolution source is unavailable: {row['package']} {row['version']}")
    # A clarification can select one of several shipped licenses. In that
    # case the selected file must agree with the exact pinned upstream text.
    if any(is_license_filename(path.name) for path in root.iterdir()):
        selected = root / Path(row["file"]).name if "file" in row else None
        require(selected is not None and is_license_filename(selected.name)
                and selected.is_file() and not selected.is_symlink()
                and row["source_commit"] == row["package_commit"]
                and sha256(selected.read_bytes().replace(b"\r\n", b"\n")) == row["sha256"],
                f"packaged license differs from pinned source: {row['package']} {row['version']}")
    vcs_path = root / ".cargo_vcs_info.json"
    if row["package_commit"] is None:
        require(not vcs_path.exists(),
                f"Cargo license resolution package acquired a VCS pin: {row['package']} {row['version']}")
    else:
        require(vcs_path.is_file() and not vcs_path.is_symlink(),
                f"Cargo license resolution has no published VCS pin: {row['package']} {row['version']}")
        try:
            vcs = json.loads(vcs_path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as error:
            raise ValueError(f"invalid Cargo package VCS pin: {row['package']} {row['version']}") from error
        require(vcs.get("git", {}).get("sha1") == row["package_commit"],
                f"Cargo package commit changed: {row['package']} {row['version']}")
    return package


def target_clarifications(target: str, catalog: dict) -> list[dict]:
    """Bind upstream license text to Cargo.lock and the published crate source pin."""
    config = load_crate_config()
    checksums = cargo_lock_checksums()
    result = []
    for row in config["clarifications"]:
        if target not in row["targets"]:
            continue
        package = verify_resolution_package(row, catalog, checksums)
        result.append({
            "package_id": package["id"], "name": row["package"], "version": row["version"],
            "declared_expression": row["declared_expression"], "license_id": row["license_id"],
            "repository": row["repository"], "package_commit": row["package_commit"],
            "registry_checksum": row["registry_checksum"], "source_commit": row["source_commit"],
            "file": row["file"], "sha256": row["sha256"], "source_note": row["source_note"],
            "inherited_sha256": row.get("inherited_sha256"),
        })
    return result


def target_public_dedications(target: str, catalog: dict) -> list[dict]:
    config = load_crate_config()
    checksums = cargo_lock_checksums()
    result = []
    for row in config["public_dedications"]:
        if target not in row["targets"]:
            continue
        package = verify_resolution_package(row, catalog, checksums)
        result.append({
            "package_id": package["id"], "name": row["package"], "version": row["version"],
            "declared_expression": row["declared_expression"], "license_id": row["license_id"],
            "repository": row["repository"], "package_commit": row["package_commit"],
            "registry_checksum": row["registry_checksum"],
        })
    return result


def target_unresolved(target: str, tree_output: str) -> list[dict]:
    config = load_crate_config()
    tree_ids = {(row["name"], row["version"], row["is_path"])
                for row in parse_cargo_tree(tree_output)}
    return [row for row in config["unresolved"]
            if target in row["targets"]
            and (row["package"], row["version"], False) in tree_ids]


def cargo_about_config(target: str, tree_output: str) -> str:
    """Generate cargo-about policy with exact, hash-pinned upstream license files."""
    accepted = json.dumps(accepted_licenses(), ensure_ascii=True)
    target_value = json.dumps([target], ensure_ascii=True)
    lines = [
        f"accepted = {accepted}", f"targets = {target_value}",
        "ignore-build-dependencies = true", "ignore-dev-dependencies = true",
        "ignore-transitive-dependencies = false", "private = { ignore = true }",
    ]
    tree_ids = {(row["name"], row["version"], row["is_path"])
                for row in parse_cargo_tree(tree_output)}
    config = load_crate_config()
    checksums = cargo_lock_checksums()
    clarifications = [row for row in config["clarifications"] if target in row["targets"]]
    for row in clarifications:
        require((row["package"], row["version"], False) in tree_ids,
                f"pinned Cargo clarification is absent from target graph: {row['package']} {row['version']}")
        require(checksums.get((row["package"], row["version"])) == row["registry_checksum"],
                f"Cargo.lock checksum changed for {row['package']} {row['version']}")
    public_dedications = [row for row in config["public_dedications"] if target in row["targets"]]
    for row in public_dedications:
        require((row["package"], row["version"], False) in tree_ids,
                f"public-dedication package is absent from target graph: {row['package']} {row['version']}")
        require(checksums.get((row["package"], row["version"])) == row["registry_checksum"],
                f"Cargo.lock checksum changed for {row['package']} {row['version']}")
    unresolved = target_unresolved(target, tree_output)
    require(not unresolved, "unresolved Cargo license/NOTICE evidence: " + "; ".join(
        f"{row['package']} {row['version']}: {row['reason']}" for row in unresolved))
    grouped = {}
    for row in clarifications:
        signature = (row["license_id"], row["source_commit"], row["file"], row["sha256"])
        existing = grouped.setdefault(row["package"], signature)
        require(existing == signature,
                f"conflicting pinned upstream license sources for {row['package']}")
    # cargo-about applies a clarification by crate name, not by version.
    pinned = {(row["package"], row["version"]) for row in clarifications}
    for name, version, is_path in tree_ids:
        require(name not in grouped or (not is_path and (name, version) in pinned),
                f"Cargo clarification would cover an unpinned package: {name} {version}")
    for crate, (license_id, source_commit, file, digest) in sorted(grouped.items()):
        lines.extend((
            f"[{crate}.clarify]",
            f"license = {json.dumps(license_id, ensure_ascii=True)}",
        ))
        rows = [row for row in clarifications if row["package"] == crate]
        if any(row["source_commit"] != row["package_commit"] for row in rows):
            lines.append(f"override-git-commit = {json.dumps(source_commit, ensure_ascii=True)}")
        lines.extend((
            f"[[{crate}.clarify.git]]",
            f"path = {json.dumps(file, ensure_ascii=True)}",
            f"checksum = {json.dumps(digest, ensure_ascii=True)}",
        ))
    return "\n".join(lines) + "\n"


def run_json(argv: list[str], output: Path, *, timeout: int = 300) -> dict:
    env = os.environ.copy()
    env["CARGO_TERM_COLOR"] = "never"
    try:
        result = subprocess.run([*argv, "--output-file", str(output)], cwd=ROOT, env=env,
                                capture_output=True, timeout=timeout, check=False)
    except (OSError, subprocess.TimeoutExpired) as error:
        raise ValueError(f"could not run {argv[0]}: {error}") from error
    require(len(result.stdout) <= MAX_CARGO_ABOUT_BYTES
            and len(result.stderr) <= MAX_CARGO_ABOUT_BYTES,
            "Cargo notice command output exceeds the bounded size")
    if result.returncode != 0:
        detail = (result.stderr or result.stdout).decode("utf-8", "replace")[:4096].strip()
        raise ValueError("Cargo license resolution failed; unresolved crates must be resolved, not skipped"
                         + (": " + detail if detail else ""))
    require(output.is_file() and not output.is_symlink(), "Cargo notice output file is missing")
    try:
        with output.open("rb") as stream:
            raw = stream.read(MAX_CARGO_ABOUT_BYTES + 1)
    except OSError as error:
        raise ValueError(f"could not read Cargo notice output: {error}") from error
    require(len(raw) <= MAX_CARGO_ABOUT_BYTES,
            "Cargo notice output exceeds the bounded size")
    try:
        return json.loads(raw)
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        raise ValueError("Cargo notice command returned invalid JSON") from error


def cargo_about_data(target: str, tree_output: str) -> dict:
    with tempfile.TemporaryDirectory(prefix="iris-cargo-about-") as directory:
        config = Path(directory) / "about.toml"
        config.write_text(cargo_about_config(target, tree_output), encoding="utf-8")
        # Upstream license files are pinned to the crate VCS commit or an explicit, reviewed upstream commit.
        return run_json([
            "cargo", "about", "generate", "--manifest-path", str(MANIFEST),
            "--config", str(config), "--locked", "--fail", "--format", "json",
        ], Path(directory) / "about.json")


def package_root(package: dict) -> Path:
    return Path(package["manifest_path"]).parent


def source_file(source: str, used_by: list[str], roots: dict[str, Path], names: list[str]) -> Path:
    candidate = Path(source)
    candidates = [candidate] if candidate.is_absolute() else [roots[package_id] / candidate
                                                                 for package_id in used_by]
    for path in candidates:
        if path.is_symlink() or not path.is_file():
            continue
        resolved = path.resolve()
        for package_id in used_by:
            root = roots[package_id]
            try:
                resolved.relative_to(root.resolve())
            except ValueError:
                continue
            return resolved
    raise ValueError("license source file is missing for dependency package(s): " + ", ".join(names))


def collect_package_notices(package_ids: set[str], catalog: dict) -> list[dict]:
    embedded = json.loads(POLICY.read_text(encoding="utf-8"))["cargo_embedded_notices"]
    packages_by_id = {package["id"]: package for package in catalog.get("packages", [])}
    require(package_ids <= packages_by_id.keys(), "Cargo notice packages are absent from the package catalog")
    result = []
    for package_id in sorted(package_ids):
        package = packages_by_id[package_id]
        if not package.get("source"):
            continue
        root = package_root(package)
        require(root.is_dir() and not root.is_symlink(),
                f"dependency source is unavailable for {package['name']} {package['version']}")
        files = {path.name: path for path in root.iterdir()
                 if path.name.upper().split(".", 1)[0] in NOTICE_NAMES
                 and not path.is_symlink() and path.is_file()}
        # Vendored runtime code can have separate terms from its Rust wrapper.
        # Do not sweep in unrelated test fixtures and build tools recursively.
        pin = embedded.get(package["name"])
        if pin is not None:
            require(pin["version"] == package["version"] and pin["files"],
                    f"review embedded notices for {package['name']} {package['version']}")
            for name in pin["files"]:
                path = root / safe_artifact_path(name)
                require(path.resolve().is_relative_to(root.resolve()) and path.is_file()
                        and not path.is_symlink(), f"missing embedded notice: {package['name']} {name}")
                files[name] = path
        for name, path in sorted(files.items()):
            data = path.read_bytes()
            digest = sha256(data)
            if pin and name in pin["files"]:
                require(digest == pin["files"][name], f"changed embedded notice: {package['name']} {name}")
            try:
                text = data.decode("utf-8")
            except UnicodeDecodeError as error:
                raise ValueError(f"non-UTF-8 notice in {package['name']} {package['version']}: {name}") from error
            result.append({
                "package_id": package_id,
                "name": package["name"],
                "version": package["version"],
                "file": name,
                "sha256": digest,
                "text": text,
            })
    return result


def cargo_runtime_tree(target: str) -> str:
    """Resolve the Iris package's target-specific runtime graph with Cargo itself."""
    argv = [
        "cargo", "tree", "--locked", "--offline", "--color", "never",
        "--manifest-path", str(MANIFEST.relative_to(ROOT)), "--target", target,
        "--edges", "normal,no-proc-macro", "--prefix", "none", "--format", "{p}",
        "--package", "iris-ui-shell",
    ]
    env = os.environ.copy()
    env["CARGO_TERM_COLOR"] = "never"
    try:
        result = subprocess.run(argv, cwd=ROOT, env=env, capture_output=True,
                                timeout=300, check=False)
    except (OSError, subprocess.TimeoutExpired) as error:
        raise ValueError(f"could not resolve Cargo product dependency graph: {error}") from error
    require(len(result.stdout) <= MAX_CARGO_ABOUT_BYTES
            and len(result.stderr) <= MAX_CARGO_ABOUT_BYTES,
            "Cargo product dependency graph output exceeds the bounded size")
    if result.returncode != 0:
        detail = (result.stderr or result.stdout).decode("utf-8", "replace")[:4096].strip()
        raise ValueError("Cargo product dependency graph failed"
                         + (": " + detail if detail else ""))
    try:
        return result.stdout.decode("utf-8")
    except UnicodeDecodeError as error:
        raise ValueError("Cargo product dependency graph is not UTF-8") from error


def parse_cargo_tree(tree_output: str) -> list[dict]:
    """Parse package identities emitted by `cargo tree --prefix none --format {p}`."""
    result = []
    seen = set()
    for raw_line in tree_output.splitlines():
        line = raw_line.strip()
        if not line:
            continue
        if line.endswith(" (*)"):
            line = line[:-4]
        match = re.fullmatch(r"([A-Za-z0-9_-]+) v(\S+?)(?: \((.+)\))?", line)
        require(match is not None, "unexpected Cargo product tree package identity")
        name, version, location = match.groups()
        is_path = bool(location and (location.startswith(("/", "\\", "file://", "./", "../"))
                                     or re.match(r"^[A-Za-z]:[\\/]", location)))
        key = (name, version, is_path, location)
        if key not in seen:
            seen.add(key)
            result.append({"name": name, "version": version, "is_path": is_path,
                           "location": location})
    require(result, "Cargo product dependency tree is empty")
    return result


def cargo_about_catalog(data: dict) -> dict:
    rows = data.get("crates")
    require(isinstance(rows, list) and rows, "cargo-about returned no package catalog")
    packages = []
    seen = set()
    for row in rows:
        require(isinstance(row, dict) and isinstance(row.get("package"), dict),
                "invalid cargo-about package catalog row")
        package = row["package"]
        package_id, name, version = package.get("id"), package.get("name"), package.get("version")
        require(isinstance(package_id, str) and package_id
                and isinstance(name, str) and name
                and isinstance(version, str) and version
                and isinstance(package.get("manifest_path"), str),
                "cargo-about package identity or source path is incomplete")
        require(package_id not in seen, f"duplicate cargo-about package identity: {name} {version}")
        require(package.get("source") is None or isinstance(package.get("source"), str),
                f"invalid cargo-about package source: {name} {version}")
        seen.add(package_id)
        packages.append(package)
    return {"packages": packages}


def runtime_external_package_ids(catalog: dict, tree_output: str) -> set[str]:
    """Map external runtime crates; first-party workspace paths need no third-party notice."""
    packages = {package["id"]: package for package in catalog.get("packages", [])}
    by_identity = {}
    for package in packages.values():
        key = (package["name"], package["version"])
        by_identity.setdefault(key, []).append(package)
    runtime = set()
    root_seen = False
    for tree_package in parse_cargo_tree(tree_output):
        name, version = tree_package["name"], tree_package["version"]
        if tree_package["is_path"]:
            # `private.ignore` removes first-party workspace crates from
            # cargo-about's catalog; their code is not a third-party notice.
            root_seen |= name == "iris-ui-shell"
            continue
        candidates = by_identity.get((name, version), [])
        require(candidates, f"Cargo product tree package is absent from cargo-about catalog: {name} {version}")
        require(len(candidates) == 1,
                f"ambiguous Cargo product tree package identity: {name} {version}")
        runtime.add(candidates[0]["id"])
    require(root_seen, "Cargo product tree does not contain the Iris root")
    return runtime


def is_license_filename(name: str) -> bool:
    upper = name.upper()
    return upper in ("LICENSE", "LICENCE", "COPYING") or any(
        upper.startswith(prefix + ".") or upper.startswith(prefix + "-")
        for prefix in ("LICENSE", "LICENCE", "COPYING"))


def apache_package_rows(row: dict, packages: dict, roots: dict, evidence: dict) -> list[dict]:
    """Split cargo-about's shared canonical fallback by actual shipped evidence."""
    rows = {}
    grants = []
    shared_terms = None
    for usage in sorted(row["used_by"], key=lambda item: item["crate"]["id"]):
        package_id = usage["crate"]["id"]
        if package_id not in packages:
            continue
        package = packages[package_id]
        key = f"{package['name']}-{package['version']}"
        # This row supplies one requirement; other rows (e.g. Unicode-3.0)
        # still apply to conjunctive expressions.
        expression = package["declared_license"]
        require("Apache-2.0" in re.findall(r"[A-Za-z0-9][A-Za-z0-9.+-]*", expression),
                f"no Apache-2.0 declaration for {key}")
        root = roots[package_id]
        require(root.is_dir() and not root.is_symlink(), f"missing package source for {key}")
        for path in sorted(root.iterdir()):
            if not is_license_filename(path.name) or path.is_symlink() or not path.is_file():
                continue
            text = path.read_text(encoding="utf-8")
            digest = sha256(text.encode())
            license_id = "Apache-2.0"
            # Compare the terms (sections 1–9), not the optional application appendix.
            # The rendered document retains the complete original file, not normalized text.
            terms, _, appendix = " ".join(text.split()).partition("END OF TERMS AND CONDITIONS")
            terms = terms.strip().replace("https://www.apache.org/licenses/", "http://www.apache.org/licenses/")
            if sha256(terms.encode()) == evidence["terms_sha256"]:
                if not appendix and shared_terms is None:
                    shared_terms = digest
            elif digest == evidence["grant_sha256"].get(key):
                grants.append(usage)
            elif "MIT" in expression.split(" OR ") and digest == evidence["mit_alternative_sha256"].get(key):
                license_id = "MIT"
            else:
                continue
            resolved = rows.setdefault(digest, {"id": license_id, "source_path": str(path),
                                                "text": text, "used_by": []})
            resolved["used_by"].append(usage)
            break
        else:
            raise ValueError(f"no verified Apache license or pinned alternative for {key}")
    if grants:
        require(shared_terms is not None, "Apache package grants require complete packaged terms")
        rows[shared_terms]["used_by"].extend(grants)
    return list(rows.values())


def parse_about_data(data: dict, target: str, tree_output: str) -> tuple[list[dict], list[dict], list[dict], list[dict], dict]:
    require(isinstance(data, dict), "invalid cargo-about JSON")
    licenses = data.get("licenses")
    require(isinstance(licenses, list) and licenses, "cargo-about returned no license texts")
    catalog = cargo_about_catalog(data)
    packages_by_id = {package["id"]: package for package in catalog["packages"]}
    roots = {package_id: package_root(package) for package_id, package in packages_by_id.items()}
    clarifications = target_clarifications(target, catalog)
    public_dedications = target_public_dedications(target, catalog)
    unresolved = target_unresolved(target, tree_output)
    require(not unresolved, "unresolved Cargo license/NOTICE evidence: " + "; ".join(
        f"{row['package']} {row['version']}: {row['reason']}" for row in unresolved))
    policy = json.loads(POLICY.read_text(encoding="utf-8"))
    public_by_id = {row["package_id"]: row for row in public_dedications}

    runtime_ids = runtime_external_package_ids(catalog, tree_output)
    reported = {}
    for row in licenses:
        require(isinstance(row, dict), "invalid cargo-about license row")
        used_by = row.get("used_by")
        require(isinstance(used_by, list) and used_by,
                "license text or package attribution is missing")
        for usage in used_by:
            require(isinstance(usage, dict) and isinstance(usage.get("crate"), dict),
                    "invalid cargo-about license attribution")
            package = usage["crate"]
            package_id = package.get("id")
            name, version = package.get("name"), package.get("version")
            require(isinstance(package_id, str) and package_id and isinstance(name, str) and name
                    and isinstance(version, str) and version,
                    "cargo-about package identity is incomplete")
            require(package_id in packages_by_id,
                    f"cargo-about included an unknown package: {name} {version}")
            known = packages_by_id[package_id]
            require(name == known["name"] and version == known["version"],
                    f"cargo-about package identity differs from its catalog: {name} {version}")
            if package_id in runtime_ids:
                expression = known.get("license") or ""
                expression = policy["legacy_cargo_license_aliases"].get(expression, expression)
                require(expression,
                        f"Cargo license metadata is missing for {name} {version}")
                reported[package_id] = {
                    "id": package_id, "name": name, "version": version,
                    "declared_license": expression,
                }
    missing = runtime_ids - reported.keys()
    require(not missing, "cargo-about omitted linked runtime dependency packages: " + ", ".join(
        f"{packages_by_id[package_id]['name']} {packages_by_id[package_id]['version']}"
        for package_id in sorted(missing)))
    packages = sorted(reported.values(), key=lambda row: (row["name"].casefold(), row["version"], row["id"]))
    package_ids = set(reported)
    package_license_ids = {package_id: set() for package_id in package_ids}
    resolved = []
    for row in licenses:
        if row.get("id") == "Apache-2.0" and row.get("source_path") is None:
            resolved.extend(apache_package_rows(row, reported, roots, policy["cargo_apache_package_evidence"]))
        else:
            resolved.append(row)
    texts = {}
    for row in resolved:
        require(isinstance(row, dict), "invalid cargo-about license row")
        license_id, text = row.get("id"), row.get("text")
        source = row.get("source_path")
        used_by = row.get("used_by")
        require(isinstance(license_id, str) and license_id.strip()
                and isinstance(text, str) and text.strip()
                and isinstance(used_by, list) and used_by,
                "license text or package attribution is missing")
        package_ids_for_license = []
        package_names = []
        for usage in used_by:
            require(isinstance(usage, dict) and isinstance(usage.get("crate"), dict),
                    "invalid cargo-about license attribution")
            crate = usage["crate"]
            package_id = crate.get("id")
            require(isinstance(package_id, str) and package_id in packages_by_id,
                    "license attribution names a package absent from the cargo-about catalog")
            if package_id not in package_ids:
                continue
            package_ids_for_license.append(package_id)
            package_names.append(f"{packages_by_id[package_id]['name']} {packages_by_id[package_id]['version']}")
            package_license_ids[package_id].add(license_id)
        package_ids_for_license = sorted(set(package_ids_for_license))
        package_names = sorted(set(package_names), key=str.casefold)
        if not package_ids_for_license:
            continue
        require(text not in ("TODO", "UNLICENSED"),
                "unresolved license text for dependency package(s): " + ", ".join(package_names))
        remote = [item for item in clarifications
                  if item["package_id"] in package_ids_for_license and item["license_id"] == license_id]
        text_bytes = text.encode("utf-8")
        source_kind = ""
        source_bytes = b""
        if remote and sha256(text_bytes) in {item["sha256"] for item in remote}:
            source_kind = "upstream-git"
            source_bytes = text_bytes
        elif source is not None:
            require(isinstance(source, str) and source.strip(), "invalid cargo-about license source path")
            source_path = source_file(source, package_ids_for_license, roots, package_names)
            source_bytes = source_path.read_bytes()
            try:
                text = source_bytes.decode("utf-8")
            except UnicodeDecodeError as error:
                raise ValueError("non-UTF-8 license in dependency package(s): " + ", ".join(package_names)) from error
            source_kind = "package-file"
        else:
            exact_dedications = all(
                package_id in public_by_id
                and public_by_id[package_id]["license_id"] == license_id
                and reported[package_id]["declared_license"] == license_id
                for package_id in package_ids_for_license
            )
            if license_id not in policy["cargo_public_dedication_licenses"] or not exact_dedications:
                raise ValueError("license text has no package or pinned upstream source for dependency package(s): "
                                 + ", ".join(package_names))
            source_bytes = text_bytes
            source_kind = "canonical-public-dedication"
        require(not re.search(r"<\s*(?:year|copyright\s+holders?|copyright\s+holder)\s*>", text, re.I),
                "unresolved license placeholder for dependency package(s): " + ", ".join(package_names))
        digest = sha256(source_bytes)
        entry = texts.setdefault((license_id, digest), {
            "id": license_id, "sha256": digest, "source_sha256": digest,
            "source_kind": source_kind, "package_ids": [], "text": text,
        })
        entry["package_ids"] = sorted(set(entry["package_ids"]).union(package_ids_for_license))
    license_texts = list(texts.values())
    require(all(package_license_ids[package_id] for package_id in package_ids),
            "a linked runtime dependency has no resolved license text")
    for clarification in clarifications:
        require(clarification["license_id"] in package_license_ids[clarification["package_id"]],
                f"clarified license is absent from cargo-about output: {clarification['name']} {clarification['version']}")
        primary = texts.get((clarification["license_id"], clarification["sha256"]))
        label = f"{clarification['name']} {clarification['version']}"
        require(primary and clarification["package_id"] in primary["package_ids"],
                f"upstream license text does not match its pinned bytes: {label}")
        # Reuse an exact historical notice already supplied by a linked package.
        if digest := clarification["inherited_sha256"]:
            inherited = texts.get((clarification["license_id"], digest))
            require(inherited is not None, f"missing inherited license text: {label}")
            inherited["package_ids"] = sorted(set(inherited["package_ids"]) | {clarification["package_id"]})
    packages = [dict(package, license_ids=sorted(package_license_ids[package["id"]]))
                for package in packages]
    license_texts.sort(key=lambda row: (row["id"].casefold(), row["id"], row["sha256"]))
    return packages, license_texts, clarifications, public_dedications, catalog


def load_font_notices() -> list[dict]:
    result = []
    for name, filename, relative, expected in FONT_NOTICES:
        data = (ROOT / relative).read_bytes()
        require(sha256(data) == expected, "bundled font notice differs from pinned bytes: " + filename)
        result.append({"name": name, "file": filename, "sha256": expected, "text": data.decode("utf-8")})
    return result


def platform_for_target(target: str) -> str:
    if target == "x86_64-unknown-linux-gnu":
        return "linux"
    if target == "aarch64-apple-darwin":
        return "macos"
    if target == "x86_64-pc-windows-msvc":
        return "windows"
    raise ValueError("unsupported release target triple: " + target)


def safe_artifact_path(value: str) -> str:
    require(isinstance(value, str), "unsafe third-party notice artifact path")
    path = PurePosixPath(value)
    require(isinstance(value, str) and value and "\\" not in value and not path.is_absolute()
            and all(part not in ("", ".", "..") for part in path.parts),
            "unsafe third-party notice artifact path")
    return path.as_posix()


def render(data: dict, target: str, tree_output: str) -> tuple[bytes, dict]:
    packages, license_texts, clarifications, public_dedications, catalog = parse_about_data(
        data, target, tree_output)
    package_ids = {package["id"] for package in packages}
    package_notices = collect_package_notices(package_ids, catalog)
    fonts = load_font_notices()

    lines = [
        "Iris third-party notices",
        f"Target: {target}",
        "",
        "This file covers the Rust runtime dependencies resolved for this Iris build and the bundled fonts listed below.",
        "License texts and package-provided notices are reproduced from package files or pinned upstream sources.",
        "Canonical public-dedication text is used only for exact Cargo declarations of CC0-1.0 or WTFPL.",
        "",
        "## Rust packages",
        "",
    ]
    for package in packages:
        declared = (f" (Cargo declares {package['declared_license']})"
                    if package["declared_license"] != " OR ".join(package["license_ids"]) else "")
        lines.append(f"- {package['name']} {package['version']} — {', '.join(package['license_ids'])}{declared}")
    lines.extend(("", "## License texts", ""))
    packages_by_id = {package["id"]: package for package in packages}
    for license_row in license_texts:
        lines.append(f"### {license_row['id']} ({license_row['sha256'][:12]})")
        if license_row["source_kind"] == "canonical-public-dedication":
            lines.append("Canonical public-dedication text for the exact Cargo-declared license.")
        lines.append("Used by:")
        for package_id in license_row["package_ids"]:
            package = packages_by_id[package_id]
            lines.append(f"- {package['name']} {package['version']}")
        lines.extend(("", license_row["text"], ""))
    if package_notices:
        lines.extend(("## Additional package notices", ""))
        for notice in package_notices:
            package = packages_by_id[notice["package_id"]]
            lines.append(f"### {package['name']} {package['version']} — {notice['file']}")
            lines.extend(("", notice["text"], ""))
    lines.extend(("## Bundled fonts", ""))
    for font in fonts:
        lines.append(f"### {font['name']} — {font['file']}")
        lines.extend(("", font["text"], ""))
    document_text = "\n".join(lines)
    if not document_text.endswith("\n"):
        document_text += "\n"
    require(all(row["text"] in document_text for row in license_texts + package_notices + fonts),
            "generated notice file omits a resolved license or NOTICE text")
    document = document_text.encode("utf-8")
    manifest = {
        "schema": 1,
        "target": target,
        "packages": [
            {key: package[key] for key in ("id", "name", "version", "declared_license", "license_ids")}
            for package in packages
        ],
        "license_texts": [
            {key: license_row[key] for key in ("id", "sha256", "source_sha256", "source_kind", "package_ids")}
            for license_row in license_texts
        ],
        "package_notices": [
            {key: notice[key] for key in ("package_id", "name", "version", "file", "sha256")}
            for notice in package_notices
        ],
        "manual_assets": [
            {key: font[key] for key in ("name", "file", "sha256")}
            for font in fonts
        ],
        "clarifications": [
            {key: row[key] for key in ("package_id", "name", "version", "declared_expression", "license_id",
                                       "repository", "package_commit", "registry_checksum", "source_commit",
                                       "file", "sha256", "source_note")}
            for row in clarifications
        ],
        "public_dedications": [
            {key: row[key] for key in ("package_id", "name", "version", "declared_expression", "license_id",
                                       "repository", "package_commit", "registry_checksum")}
            for row in public_dedications
        ],
        "artifact_sha256": sha256(document),
        "artifact_bytes": len(document),
    }
    return document, manifest


def generate(target: str, output: Path, manifest_path: Path, artifact_path: str) -> dict:
    require(re.fullmatch(r"[A-Za-z0-9_-]+", target) is not None, "invalid Rust target triple")
    artifact_path = safe_artifact_path(artifact_path)
    platform = platform_for_target(target)
    policy = json.loads(POLICY.read_text(encoding="utf-8"))
    require(artifact_path == policy["required_notice_paths"][platform],
            "third-party notice artifact path differs from release policy")
    # Use cargo-about's active-package catalog instead of workspace-wide metadata;
    # the latter resolves unrelated workspace/dev crates and can fail offline.
    tree_output = cargo_runtime_tree(target)
    data = cargo_about_data(target, tree_output)
    document, manifest = render(data, target, tree_output)
    manifest["artifact_path"] = artifact_path
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_bytes(document)
    manifest_path.parent.mkdir(parents=True, exist_ok=True)
    manifest_path.write_text(json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    return manifest


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--manifest", type=Path, required=True)
    parser.add_argument("--artifact-path", required=True,
                        help="safe path relative to dist/<platform> for release-policy evidence")
    args = parser.parse_args()
    try:
        manifest = generate(args.target, args.output, args.manifest, args.artifact_path)
    except (OSError, ValueError, KeyError, TypeError) as error:
        print(f"third-party notices: {error}", file=sys.stderr)
        return 1
    print(f"generated {len(manifest['packages'])} Rust dependency notices for {args.target}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
