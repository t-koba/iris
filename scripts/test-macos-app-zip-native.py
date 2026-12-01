#!/usr/bin/env python3
"""Exercise the ZIP verifier with local macOS tools and a synthetic app."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import plistlib

ROOT = Path(__file__).resolve().parents[1]
VERIFIER = ROOT / "scripts/macos-app-zip-smoke.py"


def run(args, *, cwd, env):
    result = subprocess.run(args, cwd=cwd, env=env, stdin=subprocess.DEVNULL,
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                            timeout=120, check=False)
    if result.returncode:
        raise RuntimeError("macOS ZIP native rehearsal command failed")
    return result.stdout


def main():
    if sys.platform != "darwin":
        raise SystemExit("native ZIP rehearsal requires macOS")
    with tempfile.TemporaryDirectory(prefix="iris-zip-native-") as temporary:
        root = Path(temporary)
        env = {"PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "HOME": str(root),
               "TMPDIR": str(root), "LC_ALL": "C", "MACOSX_DEPLOYMENT_TARGET": "14.0"}
        if os.environ.get("DEVELOPER_DIR"):
            env["DEVELOPER_DIR"] = os.environ["DEVELOPER_DIR"]
        app = root / "Iris.app"
        executable_dir = app / "Contents/MacOS"
        executable_dir.mkdir(parents=True)
        with (app / "Contents/Info.plist").open("wb") as stream:
            plistlib.dump({"CFBundleIdentifier": "dev.tk.iris.zipfixture",
                           "CFBundleExecutable": "Iris", "CFBundlePackageType": "APPL"}, stream)
        source = root / "main.c"
        source.write_text("int main(void) { return 0; }\n", encoding="utf-8")
        executable = executable_dir / "Iris"
        run(["/usr/bin/clang", str(source), "-o", str(executable)], cwd=root, env=env)
        run(["/usr/bin/codesign", "--force", "--sign", "-", "--timestamp=none", str(app)],
            cwd=root, env=env)
        archive = root / "Iris-macos.zip"
        run(["/usr/bin/ditto", "-c", "-k", "--sequesterRsrc", "--keepParent",
             str(app), str(archive)], cwd=root, env=env)
        evidence = root / "evidence.json"
        for command, option in (("verify", "--output"), ("check", "--evidence")):
            run([sys.executable, str(VERIFIER), command, "--zip", str(archive),
                 "--mode", "unsigned", option, str(evidence)], cwd=root, env=env)
        record = json.loads(evidence.read_text(encoding="utf-8"))
        if (record.get("artifact") != archive.name or record.get("mode") != "unsigned"
                or record.get("bytes") != archive.stat().st_size
                or record.get("sha256") != hashlib.sha256(archive.read_bytes()).hexdigest()
                or record.get("codesign") is not True or str(root) in evidence.read_text(encoding="utf-8")):
            raise SystemExit("native ZIP evidence did not bind the synthetic archive")
    print("macOS synthetic ZIP extraction and signature verification passed")


if __name__ == "__main__":
    main()
