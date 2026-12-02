#!/usr/bin/env python3
"""Offline contracts; only the release macOS runner can prove native install and GUI startup."""

import hashlib
import importlib.util
import os
import shutil
import subprocess
import sys
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

sys.dont_write_bytecode = True
SCRIPT = Path(__file__).with_name("macos-installer-smoke.py")
spec = importlib.util.spec_from_file_location("macos_installer_smoke", SCRIPT)
smoke = importlib.util.module_from_spec(spec)
spec.loader.exec_module(smoke)

RECEIPT_QUERY = ["/usr/sbin/pkgutil", r"--pkgs=^dev\.tk\.iris$"]


class InstallerSmokeTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.work = self.root / "work"
        self.work.mkdir()
        self.pkg = self.root / smoke.PKG_NAME
        self.pkg.write_bytes(b"staged installer fixture")
        self.digest = hashlib.sha256(self.pkg.read_bytes()).hexdigest()
        self.pkg.with_suffix(".pkg.sha256").write_text(f"{self.digest}  {self.pkg.name}\n")
        self.report = {}
        self.receipt_present = False
        self.system_app = self.root / "SystemApplications" / "Iris.app"
        self.system_binary = self.system_app / smoke.SYSTEM_EXECUTABLE_RELATIVE
        patcher = patch.object(smoke, "SYSTEM_APP", self.system_app)
        patcher.start()
        self.addCleanup(patcher.stop)

    def run_rehearsal(self):
        smoke.rehearse(self.pkg, self.work, self.report, 30)

    def test_shasum_output_from_package_directory_binds_by_basename(self):
        if shutil.which("shasum") is None:
            self.skipTest("shasum is only needed on the macOS package runner")
        result = subprocess.run(
            ["shasum", "-a", "256", self.pkg.name], cwd=self.pkg.parent,
            check=True, capture_output=True, text=True, encoding="ascii",
        )
        checksum = self.pkg.with_suffix(".pkg.sha256")
        checksum.write_text(result.stdout, encoding="ascii")
        smoke.bind_package(self.pkg, self.report)
        self.assertEqual(result.stdout, f"{self.digest}  {smoke.PKG_NAME}\n")
        self.assertEqual(self.report["pkg_sha256"], self.digest)

    def test_changed_package_never_reaches_install(self):
        self.pkg.write_bytes(b"different installer fixture")
        with patch.object(smoke, "command", return_value=(0, "test version")) as command:
            with self.assertRaisesRegex(smoke.SmokeError, "SHA-256 differs"):
                self.run_rehearsal()
        self.assertEqual([call.args[0][0] for call in command.call_args_list], ["/usr/bin/sw_vers"] * 2)
        self.assertEqual(self.report["pkg_sha256"], hashlib.sha256(self.pkg.read_bytes()).hexdigest())
        self.assertEqual(self.report["phase"], "package binding")

    def test_preexisting_system_app_blocks_install(self):
        self.system_app.mkdir(parents=True)
        with patch.object(smoke, "command", return_value=(0, "test version")) as command:
            with self.assertRaisesRegex(smoke.SmokeError, "already exists"):
                self.run_rehearsal()
        kinds = [call.args[0][0] for call in command.call_args_list]
        self.assertEqual(kinds, ["/usr/bin/sw_vers", "/usr/bin/sw_vers", "/usr/bin/xcrun"])
        self.assertFalse(any("/usr/sbin/installer" in str(part) for call in command.call_args_list for part in call.args[0]))
        self.assertEqual(self.report["phase"], "preflight")

    def test_no_matching_receipt_returns_false_for_both_pkgutil_statuses(self):
        for code in (0, 1):
            with self.subTest(code=code):
                with patch.object(smoke, "command", return_value=(code, "")) as command:
                    self.assertFalse(smoke.package_receipt_exists(self.work, {}))
                self.assertEqual(command.call_args.args[0], RECEIPT_QUERY)
                self.assertEqual(command.call_args.kwargs["allowed"], (0, 1))

    def test_nonzero_receipt_query_with_output_fails_closed(self):
        with patch.object(smoke, "command", return_value=(1, "pkgutil query failed")) as command:
            with self.assertRaisesRegex(smoke.SmokeError, "package receipt query failed"):
                smoke.package_receipt_exists(self.work, {})
        self.assertEqual(command.call_args.args[0], RECEIPT_QUERY)
        self.assertEqual(command.call_args.kwargs["allowed"], (0, 1))

    def test_preexisting_package_receipt_blocks_install(self):
        self.receipt_present = True

        def native(argv, cwd, env, **kwargs):
            if argv == RECEIPT_QUERY:
                return 0, smoke.PACKAGE_ID
            return 0, "test version"

        with patch.object(smoke, "command", side_effect=native) as command:
            with self.assertRaisesRegex(smoke.SmokeError, "receipt dev.tk.iris already exists"):
                self.run_rehearsal()
        self.assertFalse(any("/usr/sbin/installer" in str(part) for call in command.call_args_list for part in call.args[0]))
        self.assertEqual(self.report["phase"], "preflight")

    def test_unexpected_receipt_query_results_still_fail_closed(self):
        for output in ("devXtkYiris", f"{smoke.PACKAGE_ID}\ncom.example.other"):
            with self.subTest(output=output):
                def native(argv, cwd, env, **kwargs):
                    self.assertEqual(argv, RECEIPT_QUERY)
                    return 0, output

                with patch.object(smoke, "command", side_effect=native):
                    with self.assertRaisesRegex(smoke.SmokeError, "unexpected package receipt query result"):
                        smoke.package_receipt_exists(self.work, {})

    def test_only_the_installed_executable_can_reach_gui_startup(self):
        seen = {}

        def native(argv, cwd, env, **kwargs):
            if argv == RECEIPT_QUERY:
                return 0, smoke.PACKAGE_ID if self.receipt_present else ""
            if argv[:2] == ["/usr/bin/sudo", "-n"] and "/usr/sbin/installer" in argv:
                self.receipt_present = True
                self.assertEqual(argv[2:4], ["/usr/bin/env", "-i"])
                self.assertEqual(argv[-4:], ["-pkg", self.pkg, "-target", "/"])
                self.system_binary.parent.mkdir(parents=True, exist_ok=True)
                self.system_binary.write_bytes(b"installed fixture")
                self.system_binary.chmod(0o755)
                seen["installer_env"] = dict(env)
            elif argv[:3] == ["/usr/bin/sudo", "-n", "/bin/rm"]:
                self.assertEqual(argv[3:], ["-rf", self.system_app])
                shutil.rmtree(self.system_app, ignore_errors=True)
            elif argv[:3] == ["/usr/bin/sudo", "-n", "/usr/sbin/pkgutil"]:
                self.assertEqual(argv[3:], ["--forget", smoke.PACKAGE_ID])
                self.receipt_present = False
            return 0, "test version"

        with (patch.object(smoke, "command", side_effect=native) as command,
              patch.object(smoke, "startup") as startup):
            self.run_rehearsal()
        installed, _, cwd, env, _ = startup.call_args.args
        self.assertEqual(installed, self.system_binary)
        self.assertEqual(cwd, self.work)
        self.assertEqual(set(env), {"HOME", "TMPDIR", "PATH", "LANG"})
        self.assertEqual(Path(env["HOME"]), self.work / "home")
        self.assertEqual(Path(env["TMPDIR"]), self.work / "tmp")
        self.assertEqual(self.report["pkg_sha256"], self.digest)
        self.assertEqual(self.report["macos_version"], "test version")
        self.assertEqual(self.report["installed_executable"], self.system_binary.as_posix())
        self.assertEqual(self.report["package_id"], smoke.PACKAGE_ID)
        self.assertEqual(self.report["startup"], "observed on-screen Iris window")
        self.assertEqual(self.report["phase"], "uninstall")
        installers = [c for c in command.call_args_list if "/usr/sbin/installer" in c.args[0]]
        self.assertEqual(len(installers), 1)
        rms = [c for c in command.call_args_list if "/bin/rm" in c.args[0]]
        forgets = [c for c in command.call_args_list if "--forget" in c.args[0]]
        self.assertEqual(len(rms), 1)
        self.assertEqual(len(forgets), 1)
        self.assertFalse(self.system_app.exists())
        self.assertEqual(seen["installer_env"]["HOME"], str(self.work / "home"))

    def test_verification_failure_still_removes_exact_install(self):
        def native(argv, cwd, env, **kwargs):
            if argv == RECEIPT_QUERY:
                return 0, smoke.PACKAGE_ID if self.receipt_present else ""
            if "/usr/sbin/installer" in argv:
                self.receipt_present = True
                self.system_app.mkdir(parents=True, exist_ok=True)
            elif argv[:3] == ["/usr/bin/sudo", "-n", "/bin/rm"]:
                shutil.rmtree(self.system_app, ignore_errors=True)
            elif argv[:3] == ["/usr/bin/sudo", "-n", "/usr/sbin/pkgutil"]:
                self.receipt_present = False
            return 0, "test version"

        with (patch.object(smoke, "command", side_effect=native) as command,
              patch.object(smoke, "startup") as startup):
            with self.assertRaisesRegex(smoke.SmokeError, "installed executable"):
                self.run_rehearsal()
        startup.assert_not_called()
        self.assertEqual(self.report["phase"], "installed executable")
        self.assertTrue(any("/bin/rm" in c.args[0] for c in command.call_args_list))
        self.assertTrue(any("--forget" in c.args[0] for c in command.call_args_list))
        self.assertFalse(self.system_app.exists())

    def test_installer_failure_cleans_partial_bundle_and_receipt(self):
        def native(argv, cwd, env, **kwargs):
            if argv == RECEIPT_QUERY:
                return 0, smoke.PACKAGE_ID if self.receipt_present else ""
            if "/usr/sbin/installer" in argv:
                self.receipt_present = True
                self.system_app.mkdir(parents=True, exist_ok=True)
                raise smoke.SmokeError("installer exited 1 after partial install")
            if argv[:3] == ["/usr/bin/sudo", "-n", "/bin/rm"]:
                shutil.rmtree(self.system_app, ignore_errors=True)
            elif argv[:3] == ["/usr/bin/sudo", "-n", "/usr/sbin/pkgutil"]:
                self.receipt_present = False
            return 0, "test version"

        with patch.object(smoke, "command", side_effect=native) as command:
            with self.assertRaisesRegex(smoke.SmokeError, "installer exited 1"):
                self.run_rehearsal()
        self.assertFalse(self.system_app.exists())
        self.assertFalse(self.receipt_present)
        self.assertEqual(self.report["phase"], "install")
        self.assertTrue(any("/bin/rm" in call.args[0] for call in command.call_args_list))
        self.assertTrue(any("--forget" in call.args[0] for call in command.call_args_list))

    def test_gui_failure_still_removes_exact_install(self):
        def native(argv, cwd, env, **kwargs):
            if argv == RECEIPT_QUERY:
                return 0, smoke.PACKAGE_ID if self.receipt_present else ""
            if "/usr/sbin/installer" in argv:
                self.receipt_present = True
                self.system_binary.parent.mkdir(parents=True, exist_ok=True)
                self.system_binary.write_bytes(b"installed fixture")
                self.system_binary.chmod(0o755)
            elif argv[:3] == ["/usr/bin/sudo", "-n", "/bin/rm"]:
                shutil.rmtree(self.system_app, ignore_errors=True)
            elif argv[:3] == ["/usr/bin/sudo", "-n", "/usr/sbin/pkgutil"]:
                self.receipt_present = False
            return 0, "test version"

        with (patch.object(smoke, "command", side_effect=native),
              patch.object(smoke, "startup", side_effect=smoke.SmokeError("Iris did not sustain an on-screen window within 30s"))):
            with self.assertRaisesRegex(smoke.SmokeError, "on-screen window"):
                self.run_rehearsal()
        self.assertEqual(self.report["phase"], "GUI startup")
        self.assertFalse(self.system_app.exists())

    def test_uninstall_removes_only_exact_bundle_and_receipt(self):
        self.system_binary.parent.mkdir(parents=True)
        self.system_binary.write_bytes(b"installed fixture")
        self.system_binary.chmod(0o755)
        marker = self.root / "other.txt"
        marker.write_text("untouched")
        env = smoke.isolated_env(self.work)

        self.receipt_present = True

        def native(argv, cwd, env, **kwargs):
            if argv == RECEIPT_QUERY:
                return 0, smoke.PACKAGE_ID if self.receipt_present else ""
            if argv[:3] == ["/usr/bin/sudo", "-n", "/bin/rm"]:
                self.assertEqual(argv, ["/usr/bin/sudo", "-n", "/bin/rm", "-rf", self.system_app])
                shutil.rmtree(self.system_app, ignore_errors=True)
                return 0, ""
            if argv[:3] == ["/usr/bin/sudo", "-n", "/usr/sbin/pkgutil"]:
                self.assertEqual(argv, ["/usr/bin/sudo", "-n", "/usr/sbin/pkgutil", "--forget", smoke.PACKAGE_ID])
                self.receipt_present = False
                return 0, "forget ok"
            raise AssertionError(f"unexpected command: {argv}")

        with patch.object(smoke, "command", side_effect=native):
            smoke.uninstall(self.work, env)
        self.assertFalse(self.system_app.exists())
        self.assertTrue(marker.is_file())
        source = SCRIPT.read_text(encoding="utf-8")
        self.assertNotIn("shutil.rmtree(SYSTEM_APP", source)

    def executable(self, name, code):
        path = self.work / name
        path.write_text("#!/bin/sh\n" + code)
        path.chmod(0o755)
        return path

    def test_zero_exit_and_running_without_window_are_both_failures(self):
        early = self.executable("early", "exit 0\n")
        running = self.executable("running", "exec /bin/sleep 30\n")
        with patch.object(smoke, "command", return_value=(1, "")):
            with self.assertRaisesRegex(smoke.SmokeError, "exited 0"):
                smoke.startup(early, "probe", self.work, {}, 5)
            with self.assertRaisesRegex(smoke.SmokeError, "on-screen window"):
                smoke.startup(running, "probe", self.work, {}, 0.3)

    def test_window_observation_checks_live_pid_and_reaps_process(self):
        binary = self.executable("Iris", "exec /bin/sleep 30\n")
        probe = self.executable("probe", 'echo "$1" > pid\nkill -0 "$1"\n')
        smoke.startup(binary, probe, self.work, {}, 5)
        with self.assertRaises(ProcessLookupError):
            os.kill(int((self.work / "pid").read_text()), 0)

    def test_native_output_and_time_are_bounded(self):
        with self.assertRaisesRegex(smoke.SmokeError, "output bytes"):
            smoke.command(["/usr/bin/yes"], self.work, {}, seconds=5)
        with self.assertRaisesRegex(smoke.SmokeError, "timed out"):
            smoke.command(["/bin/sleep", "30"], self.work, {}, seconds=0.1)

    def test_cleanup_removes_only_scratch(self):
        scratch_file = self.work / "scratch.txt"
        scratch_file.write_text("scratch")
        self.system_binary.parent.mkdir(parents=True, exist_ok=True)
        self.system_binary.write_bytes(b"installed fixture")
        smoke.cleanup(self.work)
        self.assertFalse(self.work.exists())
        self.assertTrue(self.system_binary.is_file())

    def test_rehearsal_has_no_disk_image_or_mount_operations(self):
        source = SCRIPT.read_text(encoding="utf-8")
        for token in ("hdiutil", "HDIUTIL", "sparseimage", "SPARSE", "HFS", "is_mount", "is-mount", "detach", "volname", "--disk-size", "disk_size", "mountpoint"):
            self.assertNotIn(token, source)
        self.assertNotIn('"attach"', source)
        self.assertNotIn("'attach'", source)
        self.assertIn('SYSTEM_APP = Path("/Applications/Iris.app")', source)
        self.assertIn('PACKAGE_ID = "dev.tk.iris"', source)
        self.assertIn('"-target", "/"', source)
        self.assertIn('"/bin/rm", "-rf"', source)
        self.assertIn('"--forget"', source)
        self.assertIn("already exists on this runner", source)
        self.assertIn("os.geteuid() == 0", source)
        sudo_calls = source.count('"/usr/bin/sudo"')
        self.assertEqual(sudo_calls, 3)


class PreTagWorkflowContracts(unittest.TestCase):
    def test_ci_installs_the_exact_pre_tag_package_and_retains_bounded_evidence(self):
        validation = (SCRIPT.parents[1] / ".github/workflows/macos-runtime-validation.yml").read_text(encoding="utf-8")
        ci = (SCRIPT.parents[1] / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        release = (SCRIPT.parents[1] / ".github/workflows/release.yml").read_text(encoding="utf-8")
        package_step = validation.split("      - name: Audit pinned production package\n", 1)[1].split(
            "      - name: Validate pinned candidate\n", 1
        )[0]
        checksum = "(cd dist/macos && shasum -a 256 Iris-macos.pkg > Iris-macos.pkg.sha256)"
        smoke = "python3 scripts/macos-installer-smoke.py --pkg dist/macos/Iris-macos.pkg --output audit/macos-installer-smoke.json"
        self.assertLess(package_step.index("./scripts/package-macos-app.sh"), package_step.index(checksum))
        self.assertLess(package_step.index(checksum), package_step.index(smoke))
        self.assertIn("trap 'rm -rf dist/macos target/package-macos' EXIT", package_step)
        retention = validation.split("      - name: Retain JSON evidence only\n", 1)[1]
        self.assertIn("audit/macos-installer-smoke.json", retention)
        caller = ci.split("  macos-runtime-validation:\n", 1)[1].split("  parity-rehearsal:\n", 1)[0]
        self.assertIn("if: github.event_name == 'workflow_dispatch'", caller)
        self.assertIn("uses: ./.github/workflows/macos-runtime-validation.yml", caller)
        release_rehearsal = release.split("  rehearse-macos-installer:\n", 1)[1].split("  package-linux:\n", 1)[0]
        self.assertIn("python3 scripts/macos-installer-smoke.py --pkg dist/macos/Iris-macos.pkg", release_rehearsal)


if __name__ == "__main__":
    unittest.main()
