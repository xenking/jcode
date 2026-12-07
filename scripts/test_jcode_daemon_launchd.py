#!/usr/bin/env python3
"""Contract tests for jcode-daemon-launchd.sh, with a fake launchctl.

Nothing here talks to launchd or touches the real LaunchAgents directory.
"""
import os
import plistlib
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("jcode-daemon-launchd.sh")
LABEL = "com.xenking.jcode-daemon"

FAKE_LAUNCHCTL = """#!/bin/sh
echo "$@" >> "$FAKE_LAUNCHCTL_LOG"
case "$1" in
  print)
    [ -f "$FAKE_LAUNCHCTL_LOADED" ] || exit 113
    printf '\\tstate = running\\n\\tpid = 4242\\n\\tprogram = x\\n'
    ;;
  bootstrap) : > "$FAKE_LAUNCHCTL_LOADED" ;;
  bootout) rm -f "$FAKE_LAUNCHCTL_LOADED" ;;
esac
exit 0
"""


class DaemonLaunchdScript(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        root = Path(self.tmp.name)
        self.home = root / "home"
        self.home.mkdir()
        self.binary = root / "jcode"
        self.binary.write_text("#!/bin/sh\n")
        self.binary.chmod(0o755)
        launchctl = root / "launchctl"
        launchctl.write_text(FAKE_LAUNCHCTL)
        launchctl.chmod(0o755)
        self.log = root / "launchctl.log"
        self.loaded = root / "loaded"
        self.env = {
            "PATH": os.environ["PATH"],
            "HOME": str(self.home),
            "JCODE_DAEMON_BIN": str(self.binary),
            "JCODE_DAEMON_LAUNCHCTL": str(launchctl),
            "FAKE_LAUNCHCTL_LOG": str(self.log),
            "FAKE_LAUNCHCTL_LOADED": str(self.loaded),
        }
        self.plist = self.home / "Library/LaunchAgents" / f"{LABEL}.plist"

    def tearDown(self):
        self.tmp.cleanup()

    def run_script(self, *args, **env):
        return subprocess.run(
            ["bash", str(SCRIPT), *args],
            env={**self.env, **env},
            capture_output=True,
            text=True,
        )

    def calls(self):
        return self.log.read_text().splitlines() if self.log.exists() else []

    def mutating_calls(self):
        return [c for c in self.calls() if c.split()[0] in ("bootstrap", "bootout", "enable")]

    def test_install_writes_a_keepalive_agent_that_runs_a_supervised_serve(self):
        result = self.run_script("install")
        self.assertEqual(result.returncode, 0, result.stderr)
        agent = plistlib.loads(self.plist.read_bytes())
        self.assertEqual(agent["Label"], LABEL)
        self.assertEqual(agent["ProgramArguments"], [str(self.binary), "serve"])
        self.assertEqual(agent["EnvironmentVariables"]["JCODE_SERVE_SUPERVISED"], "1")
        self.assertIs(agent["KeepAlive"], True)
        self.assertIs(agent["RunAtLoad"], True)
        self.assertGreaterEqual(agent["ThrottleInterval"], 5)
        self.assertIs(agent["AbandonProcessGroup"], True)
        self.assertGreaterEqual(agent["ExitTimeOut"], 30)
        # It never replaces a daemon someone else started, and never takes the
        # replace path that records an owner stop.
        self.assertNotIn("--replace", agent["ProgramArguments"])
        self.assertTrue(self.loaded.exists())

    def test_install_twice_changes_nothing_and_does_not_restart_the_daemon(self):
        self.run_script("install")
        first = self.plist.read_bytes()
        self.log.write_text("")
        result = self.run_script("install")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.plist.read_bytes(), first)
        self.assertEqual(self.mutating_calls(), [])
        self.assertIn("nothing to change", result.stdout)

    def test_install_with_a_new_binary_reloads_the_agent(self):
        self.run_script("install")
        other = self.binary.with_name("jcode-next")
        other.write_text("#!/bin/sh\n")
        other.chmod(0o755)
        self.log.write_text("")
        result = self.run_script("install", JCODE_DAEMON_BIN=str(other))
        self.assertEqual(result.returncode, 0, result.stderr)
        verbs = [c.split()[0] for c in self.mutating_calls()]
        self.assertEqual(verbs, ["bootout", "enable", "bootstrap"])
        self.assertEqual(
            plistlib.loads(self.plist.read_bytes())["ProgramArguments"][0], str(other)
        )

    def test_uninstall_unloads_removes_and_is_repeatable(self):
        self.run_script("install")
        result = self.run_script("uninstall")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(self.plist.exists())
        self.assertFalse(self.loaded.exists())
        again = self.run_script("uninstall")
        self.assertEqual(again.returncode, 0, again.stderr)

    def test_status_reports_agent_and_owner_stop(self):
        self.assertIn("agent: not installed", self.run_script("status").stdout)
        self.run_script("install")
        status = self.run_script("status").stdout
        self.assertIn("agent: loaded", status)
        self.assertIn("owner stop: none", status)
        jcode_home = self.home / ".jcode"
        jcode_home.mkdir(exist_ok=True)
        (jcode_home / "owner-stop-0123456789abcdef.json").write_text("{}")
        self.assertIn("owner stop: recorded", self.run_script("status").stdout)

    def test_unknown_command_is_a_usage_error(self):
        result = self.run_script("bogus")
        self.assertEqual(result.returncode, 2)
        self.assertIn("Usage", result.stderr)


if __name__ == "__main__":
    unittest.main()
