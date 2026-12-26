"""Shared Cargo notice records for the offline release tests."""
import json
from pathlib import Path


_EMBEDDED = json.loads(Path(__file__).with_name("release-policy.json").read_text(encoding="utf-8"))["cargo_embedded_notices"]


def embedded_notices(packages):
    return [dict(package_id=p["id"], name=p["name"], version=p["version"], file=name, sha256=digest)
            for p in packages
            for name, digest in _EMBEDDED.get(p["name"], {}).get("files", {}).items()]


def merged_texts(licenses):
    merged_licenses = {}
    for row in licenses:
        key = (row["id"], row["sha256"])
        if key not in merged_licenses:
            merged_licenses[key] = dict(row, package_ids=list(row["package_ids"]))
        else:
            merged_licenses[key]["package_ids"].extend(row["package_ids"])
    return [dict(row, package_ids=sorted(set(row["package_ids"])))
            for row in merged_licenses.values()]
