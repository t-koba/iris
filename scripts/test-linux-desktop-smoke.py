#!/usr/bin/env python3
"""Offline synthetic tests; no display server, package install or real user profile."""
import contextlib
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import signal
import subprocess
import tarfile
import tempfile
import unittest
from unittest.mock import patch

SCRIPTS = Path(__file__).resolve().parent
SPEC = importlib.util.spec_from_file_location("linux_desktop_smoke", SCRIPTS / "linux-desktop-smoke.py")
smoke = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(smoke)

DESKTOP_PACKAGES = ("xvfb", "xauth", "xdotool", "x11-utils", "libxkbcommon-x11-0",
                    "libgl1-mesa-dri", "mesa-vulkan-drivers")

FIXTURE = b"""#!/bin/sh
set -eu
test -f "$1/malformed.jxl"
test -f ./malformed.jxl
test -z "${SSH_AUTH_SOCK:-}${WAYLAND_DISPLAY:-}${HTTPS_PROXY:-}"
for path in "$HOME" "$TMPDIR" "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" "$XDG_CACHE_HOME" \
    "$XDG_STATE_HOME" "$XDG_RUNTIME_DIR"; do
    test -d "$path"
done
test "$XDG_CONFIG_DIRS" = /etc/xdg
test "$XDG_DATA_DIRS" = /usr/local/share:/usr/share
printf 'synthetic startup warning\n' >&2
printf '%s' "$$" > "$HOME/pid"
mv "$HOME/pid" "$HOME/ready"
while [ ! -e "$XDG_RUNTIME_DIR/preview-requested" ]; do sleep 0.01; done
printf 'index out of bounds: the len is 4 but the index is 4\n' >&2
exec sleep 30
"""
XDPYINFO = """
name of display:    :99
 default screen number:    0
  dimensions:    1280x800 pixels (325x203 millimeters)
  depth of root window:    24 planes
"""

X11_TREE = """xwininfo: Window id: 0x50d (the root window) (has no name)

  Root window id: 0x50d (the root window) (has no name)
  Parent window id: 0x0 (none)
"""
PRIVATE_PATH = "/home/synthetic-private-user/private/customer.txt"


def entry(name, body=b"", kind=tarfile.REGTYPE, target=""):
    member = tarfile.TarInfo(name)
    member.type, member.linkname = kind, target
    member.size, member.mode = len(body), 0o755
    return member, io.BytesIO(body)


class StartupTest(unittest.TestCase):
    def setUp(self):
        self.work = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.scratch = self.work / "scratch"
        self.scratch.mkdir()
        self.archive = self.work / "Iris-linux-appdir.tar.gz"
        self.deb = self.work / "iris_test_amd64.deb"
        self.deb.write_bytes(b"synthetic DEB bytes")
        snapshots = self.work / "desktop-inputs"
        snapshots.mkdir()
        self.archive_snapshot = snapshots / self.archive.name
        self.deb_snapshot = snapshots / self.deb.name
        self.deb_snapshot.write_bytes(self.deb.read_bytes())
        self.installed_fixture = self.work / "installed-fixture"
        self.installed_fixture.write_bytes(FIXTURE)
        self.installed_fixture.chmod(0o755)
        self.report = self.work / "audit" / "linux-desktop-startup.json"
        self.profiles = []
        self.children = []
        self.input_events = []
        self.decoder_success = True
        self.window_ids = lambda: "42\n"
        self.window_title = "Iris — sample\n"
        self.x11_outputs = {("xwininfo", "-root", "-children"): X11_TREE + "     0 children.\n"}
        self.enterContext(patch.object(tempfile, "tempdir", str(self.scratch)))
        self.enterContext(patch.dict(os.environ, {"DISPLAY": ":99",
                                                  "XAUTHORITY": str(self.work / "xvfb-run.test" / "Xauthority"),
                                                  "WAYLAND_DISPLAY": "ambient", "SSH_AUTH_SOCK": "ambient",
                                                  "HTTPS_PROXY": "ambient"}))
        self.enterContext(patch.object(smoke.subprocess, "check_output", return_value=XDPYINFO))
        self.enterContext(patch.object(smoke.subprocess, "run", side_effect=self.xdotool))
        real_popen = subprocess.Popen

        def launch(args, **kwargs):
            if args[0] in ("xwininfo", "xdotool", "xprop"):
                self.assertEqual(kwargs["stderr"], subprocess.DEVNULL)
                output = self.x11_outputs.get(tuple(args))
                if output is None and args[:2] == ("xdotool", "getwindowname"):
                    output = self.window_title
                self.assertIsNotNone(output, args)
                return real_popen(["/bin/sh", "-c", 'printf "%s" "$1"; printf "%s" "$2" >&2',
                                   "probe", output, PRIVATE_PATH], **kwargs)
            binary = Path(args[0])
            if binary == Path("/usr/bin/Iris"):
                args = [self.installed_fixture, *args[1:]]
            elif binary.name == "Iris" and binary.parent == self.work:
                args = [self.installed_fixture, *args[1:]]
            else:
                self.assertTrue(binary.is_relative_to(self.scratch))
                self.assertEqual(binary.name, "AppRun")
            sample = Path(args[1])
            self.assertEqual(sample, Path(kwargs["cwd"]))
            self.assertEqual((sample / "malformed.jxl").read_bytes(), smoke.JXL_PANIC_BYTES)
            env = kwargs["env"]
            self.profiles.append(Path(env["HOME"]))
            child = real_popen(args, **kwargs)
            self.children.append(child.pid)
            return child

        self.enterContext(patch.object(smoke.subprocess, "Popen", side_effect=launch))
        self.enterContext(contextlib.redirect_stdout(io.StringIO()))

    def tearDown(self):
        self.assertEqual(list(self.scratch.iterdir()), [], "temporary extraction/profile leaked")
        for pid in self.children:
            with self.assertRaises(ChildProcessError):
                os.waitpid(pid, os.WNOHANG)

    def xdotool(self, command, *, env, timeout, **_):
        self.assertGreater(timeout, 0)
        self.assertLessEqual(timeout, 2)
        if command[1] == "search":
            self.assertEqual(command, ["xdotool", "search", "--onlyvisible", "--all", "--maxdepth", "1",
                                       "--pid", str(self.children[-1])])
            marker = Path(env["HOME"]) / "ready"
            ids = self.window_ids() if marker.is_file() else ""
            if marker.is_file():
                self.assertEqual(marker.read_text(), command[-1])
            return subprocess.CompletedProcess(command, 0 if ids else 1, ids, "")
        self.input_events.append(tuple(command))
        if command[1] == "key" and command[-1] == "space" and self.decoder_success:
            (Path(env["XDG_RUNTIME_DIR"]) / "preview-requested").touch()
        return subprocess.CompletedProcess(command, 0, "", "")


    def make_archive(self, binary=FIXTURE, extra=()):
        with tarfile.open(self.archive, "w:gz") as tar:
            for member in (entry("Iris.AppDir", kind=tarfile.DIRTYPE),
                           entry("Iris.AppDir/AppRun", binary), *extra):
                tar.addfile(*member)

    def run_phase(self, phase="appdir", timeout=3, visible=0.25):
        if phase == "appdir":
            self.archive_snapshot.write_bytes(self.archive.read_bytes())
            archive, deb = self.archive_snapshot, self.deb_snapshot
        else:
            archive, deb = self.archive, self.deb
        status = smoke.rehearse(phase, archive, deb, self.report, timeout, visible)
        report = json.loads(self.report.read_text())
        self.assertNotIn(str(self.work), self.report.read_text())
        return status, report

    def run_binary(self, timeout=3, visible=0.25):
        binary = self.work / "Iris"
        binary.write_bytes(FIXTURE)
        binary.chmod(0o755)
        try:
            status = smoke.rehearse_binary(binary, self.report, timeout, visible)
        finally:
            binary.unlink()
        report = json.loads(self.report.read_text())
        self.assertNotIn(str(self.work), self.report.read_text())
        return status, report

    def test_same_window_sustained_for_each_exact_artifact(self):
        self.make_archive(extra=(entry("Iris.AppDir/libav.so", kind=tarfile.SYMTYPE, target="libav.so.1"),
                                 entry("Iris.AppDir/libav.so.1", kind=tarfile.SYMTYPE, target="libav.so.1.2"),
                                 entry("Iris.AppDir/libav.so.1.2", b"synthetic library")))
        ok, pending = self.run_phase()
        self.assertTrue(ok, pending)
        self.assertEqual(pending["status"], "pending")
        self.assertEqual(pending["launches"]["deb"]["status"], "not_run")
        ok, report = self.run_phase("deb")
        self.assertTrue(ok, report)
        self.assertEqual(report["status"], "passed")
        self.assertEqual(report["launches"]["deb"]["entrypoint"], "/usr/bin/Iris")
        self.assertEqual(report["host"], smoke.host_details())
        self.assertTrue(all(report["host"][k] for k in ("distro", "kernel", "arch")))
        for phase, artifact in (("appdir", self.archive), ("deb", self.deb)):
            data = artifact.read_bytes()
            self.assertEqual(report["artifacts"][phase], {"name": artifact.name, "bytes": len(data),
                                                         "sha256": hashlib.sha256(data).hexdigest()})
            launch = report["launches"][phase]
            self.assertEqual(launch["status"], "passed")
            self.assertNotIn("stderr", launch)
            self.assertNotIn("x11_timeout", launch)
            self.assertGreaterEqual(launch["visible_seconds"], 0.25)
            self.assertTrue(launch["preview_requested"])
            self.assertTrue(launch["decoder_panic_observed"])
            self.assertTrue(launch["preview_closed"])
            self.assertEqual(launch["display"], {"server": "Xvfb", "display": ":99", "screen": 0,
                                                "width": 1280, "height": 800, "depth": 24})
        self.assertEqual(len(set(self.profiles)), 2)
        self.assertEqual(self.input_events[:5], [
            ("xdotool", "windowfocus", "--sync", "42"),
            ("xdotool", "key", "--clearmodifiers", "End"),
            ("xdotool", "key", "--clearmodifiers", "space"),
            ("xdotool", "windowfocus", "--sync", "42"),
            ("xdotool", "key", "--clearmodifiers", "Escape"),
        ])

    def test_visible_window_without_decoder_panic_fails_the_smoke(self):
        self.make_archive()
        self.decoder_success = False
        ok, report = self.run_phase(timeout=0.65, visible=0.1)
        self.assertFalse(ok, report)
        self.assertEqual(report["launches"]["appdir"]["detail"],
                         "malformed JPEG XL preview did not reach the decoder")
        self.assertTrue(any(command[-1:] == ("space",) for command in self.input_events))

    def test_pid_matched_visible_window_still_requires_the_iris_title(self):
        self.make_archive()
        self.window_ids = lambda: "42\n"
        self.window_title = "Another window\n"
        ok, report = self.run_phase(timeout=0.65)
        self.assertFalse(ok, report)
        self.assertEqual(report["launches"]["appdir"]["detail"],
                         "timed out waiting for a sustained visible Iris window")

    def test_same_size_artifact_change_rejected_before_installed_launch(self):
        self.make_archive()
        for artifact in (self.archive, self.deb):
            with self.subTest(artifact=artifact.name):
                ok, report = self.run_phase()
                self.assertTrue(ok, report)
                original = artifact.read_bytes()
                artifact.write_bytes(original[:-1] + bytes([original[-1] ^ 1]))
                launches_before = len(self.children)
                ok, report = self.run_phase("deb")
                self.assertFalse(ok)
                self.assertEqual(report["status"], "failed")
                self.assertIn("artifact bytes changed", report["launches"]["deb"]["detail"])
                self.assertEqual(launches_before, len(self.children))
                artifact.write_bytes(original)


    def test_fingerprint_rejects_symlinks_and_oversized_artifacts(self):
        link = self.work / "linked.deb"
        link.symlink_to(self.deb)
        with self.assertRaises(smoke.SmokeError):
            smoke.fingerprint(link)
        with patch.object(smoke, "MAX_ARTIFACT_BYTES", 4):
            with self.assertRaises(smoke.SmokeError):
                smoke.fingerprint(self.deb)

    def test_archive_uncompressed_budget_is_enforced(self):
        self.make_archive(extra=(entry("Iris.AppDir/large", b"1234"),))
        with patch.object(smoke, "MAX_ARCHIVE_CONTENT_BYTES", len(FIXTURE) + 3):
            ok, report = self.run_phase()
        self.assertFalse(ok, report)
        self.assertIn("extraction budget", report["launches"]["appdir"]["detail"])
        self.assertFalse(self.children)

    def test_launch_errors_fail_and_clean(self):
        self.make_archive(b"#!/no-such-interpreter\n")
        ok, report = self.run_phase()
        self.assertFalse(ok)
        self.assertIn("could not launch Iris", report["launches"]["appdir"]["detail"])

    def test_exit_and_signal_keep_only_bounded_redacted_stderr(self):
        log = b'#!/bin/sh\nprintf "startup failed in %s; authority %s\\n" "$PWD" "$XAUTHORITY" >&2\n'
        expected = "startup failed in <redacted>/sample; authority <redacted>\n"
        for tail, detail, truncated in (
                (b"head -c 1048576 /dev/zero >&2\nexit 6\n", "exited with code 6", True),
                (b'ulimit -c 0\nkill -ABRT "$$"\n', "terminated by signal 6 (SIGABRT)", False)):
            with self.subTest(detail=detail):
                self.make_archive(log + tail)
                ok, report = self.run_phase()
                self.assertFalse(ok)
                launch = report["launches"]["appdir"]
                self.assertIn(detail, launch["detail"])
                self.assertEqual(launch["stderr"], expected)
                self.assertEqual(launch["stderr_truncated"], truncated)

    def test_surviving_process_and_transient_windows_do_not_pass(self):
        self.make_archive()
        ids = iter(range(42, 1000))
        for windows in (lambda: "", lambda: f"{next(ids)}\n"):
            self.window_ids = windows
            ok, report = self.run_phase(timeout=0.65)
            self.assertFalse(ok)
            launch = report["launches"]["appdir"]
            self.assertIn("timed out", launch["detail"])
            self.assertEqual(launch["x11_timeout"], {"count": 0, "truncated": False, "windows": []})
            self.assertNotIn(PRIVATE_PATH, self.report.read_text())
            self.assertEqual(list(self.scratch.iterdir()), [])

    def test_timeout_reports_only_match_flags_for_a_visible_window(self):
        self.make_archive()
        self.window_ids = lambda: ""
        window = "0x40002a"
        self.x11_outputs.update({
            ("xwininfo", "-root", "-children"): X11_TREE + f'     1 child:\n     {window} "{PRIVATE_PATH}": ()\n',
            ("xwininfo", "-id", window, "-stats"): f'xwininfo: Window id: {window} "{PRIVATE_PATH}"\n'
                                                   "  Map State: IsViewable\n",
            ("xdotool", "getwindowname", str(int(window, 16))): PRIVATE_PATH + "\n",
            ("xprop", "-id", window, "-notype", "-len", "4", "_NET_WM_PID"): f"_NET_WM_PID = {os.getpid()}\n",
        })
        ok, report = self.run_phase(timeout=0.65)
        self.assertFalse(ok)
        launch = report["launches"]["appdir"]
        self.assertEqual(launch["detail"], "timed out waiting for a sustained visible Iris window")
        self.assertEqual(launch["x11_timeout"], {
            "count": 1, "truncated": False,
            "windows": [{"id": window, "title_matches": False, "pid_matches": False, "in_process_group": False}],
        })
        self.assertNotIn(PRIVATE_PATH, self.report.read_text())

    def test_cancellation_during_probe_cleans_launch(self):
        self.make_archive()

        def cancel():
            smoke.interrupted(signal.SIGTERM, None)
            return "42\n"

        self.window_ids = cancel
        with patch.object(smoke, "cancelled", None):
            ok, report = self.run_phase()
        self.assertFalse(ok, report)
        self.assertIn("interrupted by signal", report["launches"]["appdir"]["detail"])
        self.assertTrue(self.children)

    def test_cancellation_during_timeout_diagnostics_is_not_reported_as_timeout(self):
        self.make_archive()
        self.window_ids = lambda: ""

        def cancel(_pid, _env):
            smoke.interrupted(signal.SIGTERM, None)
            return {"count": None, "truncated": True, "windows": []}

        with patch.object(smoke, "cancelled", None), \
                patch.object(smoke, "x11_timeout_diagnostic", side_effect=cancel):
            ok, report = self.run_phase(timeout=0.4)
        self.assertFalse(ok, report)
        launch = report["launches"]["appdir"]
        self.assertIn("interrupted by signal", launch["detail"])
        self.assertNotIn("x11_timeout", launch)

    def test_unsafe_tar_members_rejected_before_launch(self):
        bad_members = (
            (entry("/absolute"),),
            (entry("Iris.AppDir/../escape"),),
            (entry("Iris.AppDir/AppRun"),),
            (entry("Iris.AppDir/device", kind=tarfile.FIFOTYPE),),
            (entry("Iris.AppDir/link", kind=tarfile.LNKTYPE, target="Iris.AppDir/AppRun"),),
            (entry("Iris.AppDir/link", kind=tarfile.SYMTYPE, target="/outside"),),
            (entry("Iris.AppDir/link", kind=tarfile.SYMTYPE, target="missing"),),
            (entry("Iris.AppDir/link", kind=tarfile.SYMTYPE, target="link"),),
            (entry("Iris.AppDir/link", kind=tarfile.SYMTYPE, target="AppRun"), entry("Iris.AppDir/link/child")),
        )
        for members in bad_members:
            with self.subTest(member=(members[0][0].name, members[0][0].type, members[0][0].linkname)):
                self.make_archive(extra=members)
                ok, report = self.run_phase()
                self.assertFalse(ok, report)
                self.assertIn("AppDir", report["launches"]["appdir"]["detail"])
                self.assertFalse(self.children)

    def test_release_binary_smoke_requires_decode_and_sustained_window(self):
        ok, report = self.run_binary()
        self.assertTrue(ok, report)
        self.assertEqual(report["status"], "passed")
        self.assertEqual(report["binary"]["name"], "Iris")
        self.assertEqual(report["binary"]["sha256"], hashlib.sha256(FIXTURE).hexdigest())
        self.assertTrue(report["launch"]["preview_requested"])
        self.assertTrue(report["launch"]["decoder_panic_observed"])
        self.assertTrue(report["launch"]["preview_closed"])
        self.assertGreaterEqual(report["launch"]["visible_seconds"], 0.25)
        self.assertEqual(self.input_events, [
            ("xdotool", "windowfocus", "--sync", "42"),
            ("xdotool", "key", "--clearmodifiers", "End"),
            ("xdotool", "key", "--clearmodifiers", "space"),
            ("xdotool", "windowfocus", "--sync", "42"),
            ("xdotool", "key", "--clearmodifiers", "Escape"),
        ])

    def test_release_binary_smoke_fails_without_decoder_evidence(self):
        self.decoder_success = False
        ok, report = self.run_binary(timeout=1, visible=0.1)
        self.assertFalse(ok)
        self.assertEqual(report["status"], "failed")
        self.assertEqual(report["launch"]["detail"],
                         "malformed JPEG XL preview did not reach the decoder")


class WorkflowContractTest(unittest.TestCase):
    def test_linux_release_baseline_is_built_smoked_and_documented(self):
        root = SCRIPTS.parent
        release = (root / ".github/workflows/release.yml").read_text(encoding="utf-8")
        job = release.split("  package-linux:\n", 1)[1].split("\n  windows-product-assets:", 1)[0]
        self.assertIn("    runs-on: ubuntu-24.04\n", job)
        documents = (
            ("README.md", "### Linux\n", "Ubuntu 24.04 LTS（amd64）",
             "iris_<version>_<arch>.deb", "最低検証環境"),
            ("docs/release.md", "## Linux\n", "Ubuntu 24.04 LTS (amd64)",
             "downloaded `.deb`", "minimum tested environment"),
            ("docs/release-ja.md", "## Linux\n", "Ubuntu 24.04 LTS（amd64）",
             "ダウンロードした `.deb`", "最低検証環境"),
        )
        for path, heading, baseline, asset, floor in documents:
            with self.subTest(path=path):
                text = (root / path).read_text(encoding="utf-8")
                section = text.split(heading, 1)[1]
                self.assertIn(baseline, section)
                self.assertIn(floor, section)
                self.assertLess(section.index(baseline), section.index(asset))

    def test_release_gates_staging_and_retains_bound_report(self):
        release = (SCRIPTS.parent / ".github/workflows/release.yml").read_text()
        self.assertIn("run: python3 scripts/test-linux-desktop-smoke.py", release)
        job = release.split("  package-linux:\n", 1)[1].split("\n  windows-product-assets:", 1)[0]
        deps = job.split("- name: Install system dependencies\n", 1)[1].split("- name:", 1)[0]
        for package in DESKTOP_PACKAGES:
            self.assertIn(package, deps)
        before, after = job.split("- name: Verify Debian installer\n", 1)
        gate = after.split("- name:", 1)[0]
        self.assertIn("- name: Archive Linux AppDir", before)
        self.assertIn('deb="dist/linux/iris_${version}_${arch}.deb"', gate)
        self.assertIn('"${packages[0]}" == "$deb"', gate)
        self.assertIn('./scripts/smoke-linux-deb.sh "$deb" dist/linux/Iris.AppDir', gate)
        self.assertIn("--desktop dist/linux/Iris-linux-appdir.tar.gz audit/linux-desktop-startup.json", gate)
        self.assertIn("timeout-minutes: 5", gate)
        self.assertNotIn("if:", gate)
        self.assertNotIn("continue-on-error:", gate)
        self.assertIn("- name: Stage Linux release assets", after)
        retained = after.split("- name: Retain linux audit evidence\n", 1)[1]
        self.assertIn("name: audit-linux", retained)
        self.assertIn("audit/linux-desktop-startup.json", retained)

    def test_ci_release_runs_the_pinned_jxl_in_a_release_desktop_window(self):
        ci = (SCRIPTS.parent / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        job = ci.split("  linux-release:\n", 1)[1].split("\n  windows-", 1)[0]
        deps = job.split("- name: Install system dependencies (Ubuntu)\n", 1)[1].split("- name:", 1)[0]
        for package in DESKTOP_PACKAGES:
            self.assertIn(package, deps)
        self.assertIn("python3 scripts/linux-desktop-smoke.py binary target/release/Iris", job)
        smoke_step = job.split("- name: Release-profile malformed JPEG XL desktop smoke\n", 1)[1].split("- name:", 1)[0]
        self.assertIn("xvfb-run -a", smoke_step)
        self.assertIn("audit/linux-release-jxl-desktop.json", smoke_step)
        self.assertLess(job.index("Product default release build (Ubuntu)"),
                        job.index("Release-profile malformed JPEG XL desktop smoke"))
        self.assertLess(job.index("Release-profile malformed JPEG XL desktop smoke"),
                        job.index("Package Linux AppDir and Debian installer"))
        self.assertIn("tar -C dist/linux -czf dist/linux/Iris-linux-appdir.tar.gz Iris.AppDir", job)
        self.assertIn("--desktop dist/linux/Iris-linux-appdir.tar.gz audit/linux-desktop-startup.json", job)
        self.assertIn("target/release/examples/pdf_thumbnail_smoke", job)

    def test_shared_installer_measures_copy_then_installs_it_once(self):
        install = (SCRIPTS / "smoke-linux-deb.sh").read_text()
        self.assertIn("-nolisten tcp", install)
        self.assertEqual(install.count("sudo apt-get install"), 1)
        order = ('trap cleanup EXIT', 'cp --reflink=auto -- "$deb" "$desktop_archive" "$snapshot_dir"',
                 'desktop_smoke appdir "$snapshot_dir/${desktop_archive##*/}" "$install_deb"',
                 'sudo apt-get install -y "$install_deb"', 'desktop_smoke deb "$desktop_archive" "$deb"')
        self.assertEqual([install.index(s) for s in order], sorted(install.index(s) for s in order))
        self.assertIn('sudo apt-get remove -y iris', install)
        self.assertIn('rm -rf -- "$snapshot_dir"', install)


if __name__ == "__main__":
    unittest.main()
