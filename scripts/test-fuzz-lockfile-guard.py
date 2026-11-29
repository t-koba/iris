#!/usr/bin/env python3
"""Failure-path coverage for scripts/test-fuzz-lockfiles.py."""
import os
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
GUARD = ROOT / "scripts" / "test-fuzz-lockfiles.py"
WORKSPACES = ("search/fuzz", "thumb-preview/fuzz", "ui-shell/fuzz")
SHIM = """#!/usr/bin/env python3
import os
from pathlib import Path
import sys
if sys.argv[1:3] != ["metadata", "--locked"] or "--format-version" not in sys.argv:
    sys.exit(2)
fail = os.environ.get("SHIM_FAIL_WORKSPACE", "")
if fail and Path.cwd().resolve() == Path(fail).resolve():
    print("mock stale lockfile", file=sys.stderr)
    sys.exit(101)
print('{"packages":[]}')
"""


def check(ok, message, result):
    if not ok:
        raise AssertionError(f"{message}\nstdout={result.stdout!r}\nstderr={result.stderr!r}")


def run(root, bin_dir, fail):
    env = dict(os.environ)
    env["PATH"] = os.pathsep.join([str(bin_dir), env.get("PATH", "")])
    env["SHIM_FAIL_WORKSPACE"] = str(root / "crates" / fail) if fail else ""
    return subprocess.run(["python3", str(root / "scripts" / "test-fuzz-lockfiles.py")],
                          cwd=root, env=env, capture_output=True, text=True, timeout=30)


def main():
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        (root / "scripts").mkdir()
        (root / "scripts" / "test-fuzz-lockfiles.py").write_text(GUARD.read_text())
        bin_dir = root / "bin"
        bin_dir.mkdir()
        cargo = bin_dir / "cargo"
        cargo.write_text(SHIM)
        cargo.chmod(0o755)
        for name in WORKSPACES:
            ws = root / "crates" / name
            ws.mkdir(parents=True)
            (ws / "Cargo.toml").write_text('[package]\nname = "mock"\nversion = "0.0.0"\n')
        stale = run(root, bin_dir, WORKSPACES[0])
        check(stale.returncode != 0, "stale workspace must fail", stale)
        check("fuzz lockfile stale: crates/search/fuzz" in stale.stderr, "stale workspace named", stale)
        check("fuzz lockfile OK: crates/search/fuzz" not in stale.stdout, "stale not OK", stale)
        for name in WORKSPACES[1:]:
            check(f"fuzz lockfile OK: crates/{name}" in stale.stdout, f"healthy {name} OK", stale)
        healthy = run(root, bin_dir, None)
        check(healthy.returncode == 0, "healthy must pass", healthy)
        for name in WORKSPACES:
            check(f"fuzz lockfile OK: crates/{name}" in healthy.stdout, f"healthy {name} listed", healthy)
    print("fuzz lockfile guard failure path passed")


if __name__ == "__main__":
    main()
