#!/usr/bin/env python3
"""Fast-fail guard for stale lockfiles in the detached fuzz workspaces."""

from pathlib import Path
import subprocess
import sys

root = Path(__file__).resolve().parents[1]


def main():
    workspaces = sorted(
        path for path in (root / "crates").glob("*/fuzz") if (path / "Cargo.toml").is_file()
    )
    if not workspaces:
        print("no detached fuzz workspaces found under crates/", file=sys.stderr)
        return 1

    failed = False
    for workspace in workspaces:
        relative = workspace.relative_to(root)
        result = subprocess.run(
            ["cargo", "metadata", "--locked", "--format-version", "1"],
            cwd=workspace,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            text=True,
        )
        if result.returncode != 0:
            print(f"fuzz lockfile stale: {relative}", file=sys.stderr)
            print(result.stderr.rstrip(), file=sys.stderr)
            failed = True
        else:
            print(f"fuzz lockfile OK: {relative}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
