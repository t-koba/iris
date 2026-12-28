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
LICENSES_DIR = ROOT / "packaging/third-party-notices/licenses"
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


def pinned_license_path(digest: str) -> Path:
    path = LICENSES_DIR / f"{digest}.txt"
    require(LICENSES_DIR.is_dir() and not LICENSES_DIR.is_symlink()
            and path.is_file() and not path.is_symlink()
            and sha256(path.read_bytes()) == digest,
            "pinned local license text is missing or changed: " + digest)
    return path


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
    require(isinstance(config, dict) and config.get("schema") == 3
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
        require(isinstance(row, dict) and set(row) - {"inherited_sha256", "required_feature"} == {
            "package", "version", "targets", "repository", "package_commit", "registry_checksum",
            "source_commit", "file", "sha256", "license_id", "declared_expression", "source_note",
            "source_kind", "package_file"
        }, "invalid pinned Cargo license clarification")
        require(all(isinstance(row[key], str) and row[key].strip()
                    for key in ("package", "version", "repository", "registry_checksum", "source_commit",
                                "file", "sha256", "license_id", "declared_expression", "source_kind"))
                and isinstance(row["source_note"], str), "incomplete Cargo license clarification")
        require(row["source_kind"] in ("package-file", "pinned-local")
                and (row["package_file"] is None or isinstance(row["package_file"], str)),
                "invalid Cargo clarification source kind")
        if row["source_kind"] == "package-file":
            require(isinstance(row["package_file"], str)
                    and row["package_commit"] == row["source_commit"],
                    "packaged Cargo license file lacks an exact source pin")
            safe_artifact_path(row["package_file"])
        else:
            require(row["package_file"] is None,
                    "local Cargo license pin cannot name a package file")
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
        if "required_feature" in row:
            require(isinstance(row["required_feature"], str) and row["required_feature"].strip()
                    and row["source_note"].strip(), "invalid feature-dependent clarification")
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
    expression = package.get("license") or ""
    require(row["declared_expression"] == expression
            and row["license_id"] in re.findall(r"[A-Za-z0-9][A-Za-z0-9.+-]*", expression),
            f"Cargo license resolution differs from package declaration: {row['package']} {row['version']}")
    checksum = checksums.get((row["package"], row["version"]))
    require(checksum == row["registry_checksum"],
            f"Cargo.lock checksum changed for {row['package']} {row['version']}")
    root = package_root(package)
    require(root.is_dir() and not root.is_symlink(),
            f"Cargo license resolution source is unavailable: {row['package']} {row['version']}")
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
    if "source_kind" in row:
        if row["source_kind"] == "package-file":
            selected = package_license_path(root, row["package_file"])
            require(sha256(selected.read_bytes()) == row["sha256"],
                    f"packaged license differs from pinned source: {row['package']} {row['version']}")
        else:
            pinned_license_path(row["sha256"])
    return package


def target_clarifications(target: str, catalog: dict) -> list[dict]:
    """Bind package or local license text to Cargo.lock and the published crate source pin."""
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
            "source_kind": row["source_kind"], "package_file": row["package_file"],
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
    tree = parse_cargo_tree(tree_output)
    tree_ids = {(row["name"], row["version"], row["is_path"]) for row in tree}
    return [row for row in config["unresolved"]
            if target in row["targets"]
            and (row["package"], row["version"], False) in tree_ids]


def cargo_about_config(target: str, tree_output: str) -> str:
    """Generate cargo-about policy from exact package or local license files."""
    accepted = json.dumps(accepted_licenses(), ensure_ascii=True)
    target_value = json.dumps([target], ensure_ascii=True)
    lines = [
        f"accepted = {accepted}", f"targets = {target_value}", "max-depth = 1",
        "ignore-build-dependencies = true", "ignore-dev-dependencies = true",
        "ignore-transitive-dependencies = false", "private = { ignore = true }",
    ]
    tree = parse_cargo_tree(tree_output)
    tree_ids = {(row["name"], row["version"], row["is_path"]) for row in tree}
    config = load_crate_config()
    checksums = cargo_lock_checksums()
    clarifications = [row for row in config["clarifications"] if target in row["targets"]]
    for row in clarifications:
        require((row["package"], row["version"], False) in tree_ids,
                f"pinned Cargo clarification is absent from target graph: {row['package']} {row['version']}")
        if feature := row.get("required_feature"):
            require(all(feature in package["features"] for package in tree
                        if package["name"] == row["package"] and package["version"] == row["version"]),
                    f"{row['package']} clarification requires feature {feature}")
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
        source_path = row["package_file"] if row["source_kind"] == "package-file" else None
        signature = (row["license_id"], row["source_kind"], source_path, row["sha256"])
        existing = grouped.setdefault(row["package"], signature)
        require(existing == signature,
                f"conflicting pinned license sources for {row['package']}")
    # cargo-about applies a clarification by crate name, not by version.
    pinned = {(row["package"], row["version"]) for row in clarifications}
    for name, version, is_path in tree_ids:
        require(name not in grouped or (not is_path and (name, version) in pinned),
                f"Cargo clarification would cover an unpinned package: {name} {version}")
    for crate, (license_id, source_kind, package_file, digest) in sorted(grouped.items()):
        path = package_file if source_kind == "package-file" else str(pinned_license_path(digest))
        lines.extend((
            f"[{crate}.clarify]",
            f"license = {json.dumps(license_id, ensure_ascii=True)}",
            f"[[{crate}.clarify.files]]",
            f"path = {json.dumps(path, ensure_ascii=True)}",
            f"checksum = {json.dumps(digest, ensure_ascii=True)}",
        ))
    return "\n".join(lines) + "\n"


def run_json(argv: list[str], output: Path, *, timeout: int = 300) -> tuple[dict, str]:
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
    # Clarified texts resolve from pinned local files, so an HTTP failure
    # means cargo-about fell back to fetching. Never accept such a catalog.
    require(not re.search(rb"http status: (?:408|429|500|502|503|504)\b", result.stderr),
            "Cargo license retrieval failed over HTTP; unresolved crates must be resolved, not skipped")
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
        data = json.loads(raw)
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        raise ValueError("Cargo notice command returned invalid JSON") from error
    stderr = (result.stderr or b"").decode("utf-8", "replace").strip()
    return data, stderr[:4096]


def cargo_about_data(target: str, tree_output: str) -> tuple[dict, str]:
    with tempfile.TemporaryDirectory(prefix="iris-cargo-about-") as directory:
        config = Path(directory) / "about.toml"
        config.write_text(cargo_about_config(target, tree_output), encoding="utf-8")
        # Clarified license texts are pinned local files; generation stays offline.
        return run_json([
            "cargo", "about", "generate", "--manifest-path", str(MANIFEST),
            "--config", str(config), "--locked", "--offline", "--fail", "--format", "json",
        ], Path(directory) / "about.json")


def package_root(package: dict) -> Path:
    return Path(package["manifest_path"]).parent


def package_license_files(root: Path):
    # Only reviewed embedded components use nested files (not test data or tools).
    if root.is_dir() and not root.is_symlink():
        for path in sorted(root.iterdir()):
            if is_license_filename(path.name) and not path.is_symlink() and path.is_file():
                yield path


def collect_package_notices(package_ids: set[str], catalog: dict) -> list[dict]:
    policy = json.loads(POLICY.read_text(encoding="utf-8"))
    embedded = policy["cargo_embedded_notices"]
    allowed_license_choices = set(policy["allowed_licenses"])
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
            # Some bundled routines carry their terms in source headers. Pin
            # the exact distributed bytes, not the implementation that follows.
            if pin and name in pin.get("header_lines", {}):
                count = pin["header_lines"][name]
                require(name in pin["files"] and type(count) is int and count > 0,
                        f"invalid embedded notice header: {package['name']} {name}")
                data = b"".join(data.splitlines(keepends=True)[:count])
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
        if pin and ("license_choice" in pin or "source_note" in pin):
            license_choice = pin.get("license_choice")
            source_note = pin.get("source_note")
            require(isinstance(license_choice, str) and license_choice in allowed_license_choices
                    and isinstance(source_note, str) and source_note.strip(),
                    f"invalid embedded source license selection: {package['name']}")
            text = f"Selected license for vendored source: {license_choice}\n{source_note.strip()}"
            result.append({
                "package_id": package_id,
                "name": package["name"],
                "version": package["version"],
                "file": "Vendored source license selection",
                "sha256": sha256(text.encode("utf-8")),
                "text": text,
            })
    return result


def cargo_runtime_tree(target: str) -> str:
    """Resolve the Iris package's target-specific runtime graph with Cargo itself."""
    argv = [
        "cargo", "tree", "--locked", "--offline", "--color", "never",
        "--manifest-path", str(MANIFEST.relative_to(ROOT)), "--target", target,
        "--edges", "normal,no-proc-macro", "--prefix", "none", "--format", "{p}|{f}",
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
    """Parse identities and features from the selected runtime tree."""
    result = []
    seen = set()
    for raw_line in tree_output.splitlines():
        line = raw_line.strip()
        if not line:
            continue
        if line.endswith(" (*)"):
            line = line[:-4]
        line, separator, features = line.rpartition("|")
        require(separator, "missing Cargo product tree features")
        match = re.fullmatch(r"([A-Za-z0-9_-]+) v(\S+?)(?: \((.+)\))?", line)
        require(match is not None, "unexpected Cargo product tree package identity")
        name, version, location = match.groups()
        is_path = bool(location and (location.startswith(("/", "\\", "file://", "./", "../"))
                                     or re.match(r"^[A-Za-z]:[\\/]", location)))
        key = (name, version, is_path, location, features)
        if key not in seen:
            seen.add(key)
            result.append({"name": name, "version": version, "is_path": is_path,
                           "location": location, "features": features.split(",")})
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
        # cargo-about replaces '/' with ' OR ' even in spaced legacy
        # declarations. Preserve tokens, not the extra separator whitespace.
        expression = package.get("license") or ""
        require(isinstance(expression, str), f"invalid Cargo license: {name} {version}")
        packages.append(dict(package, license=" ".join(expression.split())))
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
        upper.startswith((prefix + ".", prefix + "-", prefix + "_"))
        for prefix in ("LICENSE", "LICENCE", "COPYING"))


def apache_package_rows(row: dict, packages: dict, roots: dict, evidence: dict) -> list[dict]:
    """Split cargo-about's shared canonical fallback by actual shipped evidence."""
    rows = {}
    grants = []
    missing = []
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
        for path in package_license_files(root):
            text = path.read_bytes().decode("utf-8")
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
            resolved = rows.setdefault(digest, {"id": license_id, "text": text, "used_by": []})
            resolved["used_by"].append(usage)
            break
        else:
            missing.append(key)
    require(not missing, "no verified Apache license or pinned alternative for " + ", ".join(missing))
    if grants:
        require(shared_terms is not None, "Apache package grants require complete packaged terms")
        rows[shared_terms]["used_by"].extend(grants)
    return list(rows.values())


def parse_about_data(data: dict, target: str, tree_output: str, about_stderr: str = "") -> tuple[list[dict], list[dict], list[dict], list[dict], dict]:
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
                require(expression,
                        f"Cargo license metadata is missing for {name} {version}")
                reported[package_id] = {
                    "id": package_id, "name": name, "version": version,
                    "declared_license": expression,
                }
    problems = {f"cargo-about omitted {packages_by_id[key]['name']} {packages_by_id[key]['version']}"
                for key in runtime_ids - reported.keys()}
    packages = sorted(reported.values(), key=lambda row: (row["name"].casefold(), row["version"], row["id"]))
    package_ids = set(reported)
    package_license_ids = {package_id: set() for package_id in package_ids}
    pinned = {(item["package_id"], item["license_id"], item["sha256"]): item["source_kind"]
              for item in clarifications}
    texts = {}

    def record(row, kind, members):
        license_id, text = row["id"], row["text"]
        if text in ("TODO", "UNLICENSED") or re.search(
                r"<\s*(?:year|copyright\s+holders?|copyright\s+holder)\s*>", text, re.I):
            problems.update(f"unresolved license placeholder ({license_id}) for "
                            f"{reported[key]['name']} {reported[key]['version']}" for key in members)
            return
        digest = sha256(text.encode())
        entry = texts.setdefault((license_id, digest), {
            "id": license_id, "sha256": digest, "source_sha256": digest,
            "source_kind": kind, "package_ids": [], "text": text,
        })
        entry["package_ids"] = sorted(set(entry["package_ids"]) | members)
        for key in members:
            package_license_ids[key].add(license_id)

    for row in licenses:
        members = {usage["crate"]["id"] for usage in row["used_by"]} & package_ids
        if not members:
            continue
        license_id, text = row.get("id"), row.get("text")
        require(isinstance(license_id, str) and license_id.strip()
                and isinstance(text, str) and text.strip(), "license text or package attribution is missing")
        if license_id == "Apache-2.0" and row.get("source_path") is None:
            try:
                parts = apache_package_rows(row, reported, roots, policy["cargo_apache_package_evidence"])
            except ValueError as error:
                problems.add(f"Apache-2.0: {error}")
                continue
            for part in parts:
                record(part, "package-file", {use["crate"]["id"] for use in part["used_by"]})
            continue

        # cargo-about groups by identical text but retains only the first path,
        # which may even belong to an excluded package. Never read that path.
        data = text.encode()
        digest = sha256(data)
        kinds = {pinned[(key, license_id, digest)] for key in members
                 if (key, license_id, digest) in pinned}
        require(len(kinds) <= 1, f"conflicting license sources for {license_id}")
        kind = next(iter(kinds), "package-file")
        for key in sorted(members):
            package = reported[key]
            label = f"{package['name']} {package['version']}"
            if (key, license_id, digest) in pinned:
                continue
            if row.get("source_path") is None:
                if (license_id in policy["cargo_public_dedication_licenses"]
                        and key in public_by_id and public_by_id[key]["license_id"] == license_id
                        and package["declared_license"] == license_id):
                    kind = "canonical-public-dedication"
                else:
                    problems.add(f"{license_id}: no package or pinned local source for {label}")
            elif not any(path.read_bytes() == data for path in package_license_files(roots[key])):
                problems.add(f"missing matching {license_id} license file for {label}")
        record(row, kind, members)
    for clarification in clarifications:
        primary = texts.get((clarification["license_id"], clarification["sha256"]))
        label = f"{clarification['name']} {clarification['version']}"
        if not primary or clarification["package_id"] not in primary["package_ids"]:
            problems.add(f"{clarification['license_id']}: clarified license text does not match its pinned bytes: {label}")
        # Reuse an exact historical notice already supplied by a linked package.
        if digest := clarification["inherited_sha256"]:
            inherited = texts.get((clarification["license_id"], digest))
            if inherited is None:
                problems.add(f"missing inherited license text: {label}")
                continue
            inherited["package_ids"] = sorted(set(inherited["package_ids"]) | {clarification["package_id"]})
    detail = ""
    if about_stderr.strip():
        excerpt = " ".join(about_stderr.split())[-2000:]
        detail = f"; cargo-about stderr: {excerpt}"
    require(not problems, "unverified dependency notices: " + "; ".join(sorted(problems)) + detail)
    require(all(package_license_ids.values()), "a linked runtime dependency has no resolved license text")
    license_texts = list(texts.values())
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


def package_license_path(root: Path, value: str) -> Path:
    path = root
    for part in PurePosixPath(safe_artifact_path(value)).parts:
        path = path / part
        require(not path.is_symlink(), "packaged license path contains a symlink")
    require(path.is_file(), "packaged license file is missing")
    return path


def render(data: dict, target: str, tree_output: str, about_stderr: str = "") -> tuple[bytes, dict]:
    packages, license_texts, clarifications, public_dedications, catalog = parse_about_data(
        data, target, tree_output, about_stderr)
    package_ids = {package["id"] for package in packages}
    package_notices = collect_package_notices(package_ids, catalog)
    fonts = load_font_notices()

    lines = [
        "Iris third-party notices",
        f"Target: {target}",
        "",
        "This file covers the Rust runtime dependencies resolved for this Iris build and the bundled fonts listed below.",
        "License texts and package-provided notices are reproduced from package files or locally pinned clarification files.",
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
                                       "file", "sha256", "source_note", "source_kind", "package_file")}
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
    data, about_stderr = cargo_about_data(target, tree_output)
    document, manifest = render(data, target, tree_output, about_stderr)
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
