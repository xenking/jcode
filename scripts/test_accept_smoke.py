#!/usr/bin/env python3
"""Test receipt reuse without building Jcode or Desktop."""

from contextlib import ExitStack, redirect_stdout
import fcntl
import importlib.util
import io
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch


SPEC = importlib.util.spec_from_file_location(
    "accept_smoke", Path(__file__).with_name("accept-smoke.py")
)
SMOKE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(SMOKE)
CLI = "a" * 40
DESKTOP = "b" * 40
PASS_FLOWS = dict.fromkeys((
    "send", "queue_while_busy", "btw", "ask_answer", "image_paste",
    "transcript_scroll", "restart_restore",
), "PASS")


class ReceiptReuseTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.directory = Path(directory.name).resolve()
        self.path = self.directory / f"{CLI}-{DESKTOP}.json"

    def write_receipt(self, **fields):
        receipt = dict(schema=1, pair=dict(cli=CLI, desktop=DESKTOP),
                       flows=PASS_FLOWS, result="PASS",
                       finished_at="2026-11-25T04:00:00.123456789Z")
        receipt.update(fields)
        text = json.dumps(receipt) + "\n"
        self.path.write_text(text)
        return text

    def run_smoke(self, *flags, during_run=None):
        def fake_smoke(_args, _run, results):
            if during_run is not None:
                during_run()
            results.update(PASS_FLOWS)

        argv = ["accept-smoke.py", "--jcode-sha", CLI, "--desktop-sha", DESKTOP,
                "--receipt-dir", str(self.directory), *flags]
        stdout = io.StringIO()
        with (patch.object(sys, "argv", argv),
              patch.object(sys, "dont_write_bytecode"),
              patch.object(SMOKE, "smoke", side_effect=fake_smoke),
              redirect_stdout(stdout)):
            self.assertEqual(SMOKE.main(), 0)
        self.assertIn(f"PASS receipt: {self.path}", stdout.getvalue())

    def test_reuses_existing_pass_unchanged(self):
        original = self.write_receipt()
        self.run_smoke()
        self.assertEqual(self.path.read_text(), original)
        self.assertEqual(list(self.directory.glob("smoke-*")), [])

    def test_reuses_pass_published_while_waiting_for_lock(self):
        flock = fcntl.flock
        original = None

        def first_run_finishes(lock, operation):
            nonlocal original
            original = self.write_receipt()
            flock(lock, operation)

        with patch.object(fcntl, "flock", side_effect=first_run_finishes):
            self.run_smoke()
        self.assertEqual(self.path.read_text(), original)
        self.assertEqual(list(self.directory.glob("smoke-*")), [])

    def test_force_removes_pass_while_rerunning(self):
        self.write_receipt()
        self.run_smoke("--force", during_run=lambda: self.assertFalse(self.path.exists()))
        self.assert_new_pass()

    def test_blocked_receipt_reruns(self):
        original = self.write_receipt(result="BLOCKED", flows=dict(PASS_FLOWS, send="BLOCKED"))
        self.run_smoke(during_run=lambda: self.assertEqual(self.path.read_text(), original))
        self.assert_new_pass()

    def test_no_receipt_until_run_finishes(self):
        self.run_smoke(during_run=lambda: self.assertFalse(self.path.exists()))
        self.assert_new_pass()

    def test_native_runtime_is_removed_after_success_failure_and_term(self):
        for outcome in ("success", "failure", "term"):
            with self.subTest(outcome=outcome):
                class Fixture:
                    def __init__(self, _evidence, manifest):
                        self.scratch = Path(manifest["scratch"])

                    def start(self):
                        if outcome == "failure":
                            raise RuntimeError("fixture startup failed")
                        if outcome == "term":
                            signal.raise_signal(signal.SIGTERM)

                    def cleanup(self, _reason):
                        stopped.append(self.scratch)

                stopped = []
                verify = type("Verify", (), {"SCHEMA": 1})
                evidence = self.directory / outcome
                previous = signal.signal(signal.SIGTERM, SMOKE.stop)
                try:
                    runtime = SMOKE.instance(verify, Fixture, evidence, "fixture", "cli", "desktop")
                    if outcome == "success":
                        with runtime as app:
                            self.assertTrue(app.scratch.is_dir())
                    else:
                        with self.assertRaises(SMOKE.Blocked if outcome == "failure" else KeyboardInterrupt), runtime:
                            self.fail("start should not return")
                finally:
                    signal.signal(signal.SIGTERM, previous)
                self.assertEqual(len(stopped), 1)
                self.assertFalse(stopped[0].exists())
                self.assertTrue(evidence.exists())

    def test_never_removes_an_existing_checkout_path(self):
        checkout = self.directory / "existing"
        checkout.mkdir()
        (checkout / ".git").write_text("pre-existing worktree")
        with patch.object(SMOKE, "git", return_value=CLI) as git, \
                self.assertRaisesRegex(SMOKE.Blocked, "refusing to reuse checkout path"), \
                SMOKE.checkout(self.directory, checkout, CLI):
            self.fail("should not open a pre-existing checkout")
        git.assert_called_once_with(self.directory, "rev-parse", "--verify", f"{CLI}^{{commit}}")
        self.assertTrue((checkout / ".git").is_file())

    def test_invalid_pass_receipts_rerun(self):
        missing_flow = {name: status for name, status in PASS_FLOWS.items() if name != "send"}
        for fields in (
            {"schema": True},
            {"pair": {"cli": DESKTOP, "desktop": CLI}},
            {"flows": missing_flow},
            {"flows": dict(PASS_FLOWS, send="BLOCKED")},
            {"flows": dict(PASS_FLOWS, unexpected="PASS")},
            {"finished_at": "2026-11-25T04:00:00"},
            {"finished_at": "2026-02-30T04:00:00Z"},
        ):
            with self.subTest(fields=fields):
                original = self.write_receipt(**fields)
                self.run_smoke()
                self.assertNotEqual(self.path.read_text(), original)
                self.assert_new_pass()

    def test_duplicate_result_reruns(self):
        original = self.write_receipt().replace('"result": "PASS"', '"result": "BLOCKED", "result": "PASS"')
        self.path.write_text(original)
        self.run_smoke()
        self.assert_new_pass()

    def assert_new_pass(self):
        receipt = json.loads(self.path.read_text())
        self.assertEqual(receipt["result"], "PASS")
        self.assertTrue(Path(receipt["evidence"]).is_dir())


class EvidenceSizeTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.directory = Path(directory.name).resolve()

    def write_sparse(self, path, size):
        path.parent.mkdir(parents=True, exist_ok=True)
        with path.open("wb") as stream:
            stream.truncate(size)  # sparse: counts its apparent size without using disk

    def test_small_evidence_passes_and_build_output_fails(self):
        self.write_sparse(self.directory / "send/screenshot.png", 4 * 1024 * 1024)
        self.assertIsNone(SMOKE.evidence_oversize(self.directory))
        self.write_sparse(self.directory / "target/release/jcode", SMOKE.MAX_EVIDENCE_BYTES + 1)
        self.assertIn("over the 50 MiB limit", SMOKE.evidence_oversize(self.directory))

    def test_oversize_evidence_blocks_the_receipt(self):
        def build_copy_leaks_into_evidence(_args, run, results):
            self.write_sparse(run / "target/jcode", SMOKE.MAX_EVIDENCE_BYTES + 1)
            results.update(PASS_FLOWS)

        argv = ["accept-smoke.py", "--jcode-sha", CLI, "--desktop-sha", DESKTOP,
                "--receipt-dir", str(self.directory)]
        stdout = io.StringIO()
        with (patch.object(sys, "argv", argv),
              patch.object(sys, "dont_write_bytecode"),
              patch.object(SMOKE, "smoke", side_effect=build_copy_leaks_into_evidence),
              redirect_stdout(stdout)):
            self.assertEqual(SMOKE.main(), 2)
        receipt = json.loads((self.directory / f"{CLI}-{DESKTOP}.json").read_text())
        self.assertEqual(receipt["result"], "BLOCKED")
        self.assertIn("over the 50 MiB limit", stdout.getvalue())

    def test_builds_get_distinct_targets_by_real_checkout(self):
        home = {"JCODE_HOME": "/home/j"}
        cli = self.directory / "jcode"
        desktop = self.directory / "jcode-desktop"
        alias = self.directory / "alias"
        cli.mkdir()
        desktop.mkdir()
        alias.symlink_to(cli)
        cli_target = SMOKE.checkout_target_dir(cli, home)
        desktop_target = SMOKE.checkout_target_dir(desktop, home)
        self.assertNotEqual(cli_target, desktop_target)
        for target in (cli_target, desktop_target):
            self.assertEqual(target.parent.parent, Path("/home/j/shared-build/checkouts"))
            self.assertRegex(target.parent.name, r"^[0-9a-f]{64}$")
            self.assertEqual(target.name, "target")
        self.assertEqual(SMOKE.checkout_target_dir(alias, home), cli_target)
        self.assertEqual(SMOKE.checkout_target_dir(cli, dict(home, CARGO_TARGET_DIR="/cache/t")), Path("/cache/t"))

    def test_disposable_checkout_target_is_deleted_unless_overridden(self):
        repo = self.directory / "jcode"
        repo.mkdir()
        home = {"JCODE_HOME": str(self.directory / "home")}
        with ExitStack() as stack:
            target = SMOKE.disposable_target_dir(stack, repo, home)
            (target / "release").mkdir(parents=True)
        self.assertFalse(target.parent.exists())
        self.assertTrue((self.directory / "home/shared-build/checkouts").is_dir())
        explicit = self.directory / "explicit"
        with ExitStack() as stack:
            target = SMOKE.disposable_target_dir(stack, repo, dict(home, CARGO_TARGET_DIR=str(explicit)))
            (target / "release").mkdir(parents=True)
        self.assertTrue((explicit / "release").is_dir())


class ToolchainTests(unittest.TestCase):
    def test_explicit_developer_dir_wins(self):
        self.assertEqual(SMOKE.developer_dir({"DEVELOPER_DIR": "/custom"}, xcode="/"), "/custom")

    def test_missing_xcode_uses_command_line_tools(self):
        with tempfile.TemporaryDirectory() as directory:
            absent = str(Path(directory) / "Xcode")
            self.assertEqual(SMOKE.developer_dir({}, xcode=absent), SMOKE.COMMAND_LINE_TOOLS)
            self.assertEqual(SMOKE.developer_dir({"DEVELOPER_DIR": ""}, xcode=directory), directory)

    @unittest.skipUnless(sys.platform == "darwin", "xcrun is a macOS tool")
    def test_directory_without_toolchains_has_no_metal(self):
        with tempfile.TemporaryDirectory() as directory:
            self.assertFalse(SMOKE.has_metal(directory))

    def test_runtime_shaders_become_a_desktop_build_feature(self):
        with tempfile.TemporaryDirectory() as directory, \
                patch.object(SMOKE.subprocess, "run") as run:
            SMOKE.build(Path(directory), Path(directory) / "t", "jcode-desktop", "dev", {},
                        Path(directory) / "log", (SMOKE.RUNTIME_SHADERS,))
            SMOKE.build(Path(directory), Path(directory) / "t", "jcode", "dev", {},
                        Path(directory) / "log")
        with_features, without = (call.args[0] for call in run.call_args_list)
        self.assertEqual(with_features[-2:], ["--features", "gpui_platform/runtime_shaders"])
        self.assertNotIn("--features", without)


class DesktopLaunchGuardTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.scratch = Path(directory.name)

    def fake_verify(self, *, disclaimed=True, responsible_pid=None, start="launcher"):
        processes = []

        class Launcher:
            SUPPORTED = True

            @staticmethod
            def responsible_pid(pid):
                return responsible_pid if responsible_pid is not None else pid

        class Process:
            def __init__(self):
                self.pid = 4242
                self.stopped = False

            def terminate(self):
                self.stopped = True

            def wait(self, timeout=None):
                self.stopped = True
                return 0

        def spawn(argv, env, cwd, log):
            process = Process()
            processes.append(process)
            return process

        if start == "launcher":
            class Instance:
                def start_desktop(self, env, modes, suffix=""):
                    return spawn_desktop_process(["/bin/sleep", "30"], env=env, cwd="/tmp", log=None)
        elif start == "popen":
            class Instance:
                def start_desktop(self, env, modes, suffix=""):
                    return subprocess.Popen(["/bin/sleep", "30"])
        else:
            class Instance:
                def start_desktop(self, env, modes, suffix=""):
                    return os.getpid()

        verify = type("Verify", (), {})
        verify.desktop_launch = Launcher
        verify.spawn_desktop_process = spawn
        verify.Instance = Instance
        if disclaimed:
            verify.DESKTOP_LAUNCH_DISCLAIMED = True
        self.processes = processes
        return verify

    def test_refuses_a_verify_module_without_the_disclaimed_launcher(self):
        verify = self.fake_verify(disclaimed=False)
        with self.assertRaises(SMOKE.Blocked):
            SMOKE.require_desktop_launch(verify, self.scratch)
        self.assertEqual(self.processes, [])

    def test_refuses_a_verify_module_without_the_launcher_module(self):
        verify = self.fake_verify()
        del verify.desktop_launch
        with self.assertRaises(SMOKE.Blocked):
            SMOKE.require_desktop_launch(verify, self.scratch)

    def test_refuses_a_start_desktop_that_still_uses_popen(self):
        verify = self.fake_verify(start="popen")
        with self.assertRaises(SMOKE.Blocked):
            SMOKE.require_desktop_launch(verify, self.scratch)
        self.assertEqual(self.processes, [])

    def test_refuses_a_start_desktop_that_bypasses_the_launcher(self):
        verify = self.fake_verify(start="plain")
        with self.assertRaises(SMOKE.Blocked):
            SMOKE.require_desktop_launch(verify, self.scratch)
        self.assertEqual(self.processes, [])

    def test_refuses_a_preflight_that_stays_in_the_callers_group(self):
        verify = self.fake_verify(responsible_pid=1)
        with self.assertRaises(SMOKE.Blocked):
            SMOKE.require_desktop_launch(verify, self.scratch)
        self.assertTrue(self.processes[0].stopped)

    def test_probes_the_launcher_and_stops_the_probe(self):
        verify = self.fake_verify()
        self.assertEqual(SMOKE.require_desktop_launch(verify, self.scratch), 4242)
        self.assertTrue(self.processes[0].stopped)
        self.assertTrue((self.scratch / "launch-probe.log").exists())


if __name__ == "__main__":
    unittest.main()
