#!/usr/bin/env python3
"""Admission reclaims build litter once when the disk is short, then retries."""

import json
import fcntl
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import unittest

ADMISSION = Path(__file__).resolve().parent / "build-admission.py"
GIB = 1024**3


class Reclaim(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="jcode-admission-reclaim-")
        root = Path(self.temp.name)
        self.home, self.work = root / "home", root / "work"
        self.work.mkdir()
        self.state = self.home / ".local/state/jcode/build-admission"
        self.state.mkdir(mode=0o700, parents=True)
        self.marker = root / "reclaimed"
        # A floor larger than any real disk makes the first reservation short.
        self.policy({"floor": 2**62})

    def tearDown(self):
        self.temp.cleanup()

    def policy(self, values):
        (self.state / "policy.json").write_text(json.dumps(values))

    def collector(self, frees_space):
        script = Path(self.temp.name) / "collector"
        relax = f"printf '{{\"floor\":0}}' > '{self.state / 'policy.json'}'\n" if frees_space else ""
        script.write_text("#!/bin/sh\n"
                          f"echo \"$JCODE_BUILD_FREE_GIB $JCODE_BUILD_NEEDED_GIB\" >> '{self.marker}'\n"
                          + relax)
        script.chmod(0o755)
        return str(script)

    def admit(self, reclaim):
        env = {**os.environ, "HOME": str(self.home), "JCODE_BUILD_RECLAIM": reclaim}
        env.pop("JCODE_BUILD_LEASE_FD", None)
        return subprocess.run([sys.executable, ADMISSION, "--owner", "test", "--kind", "checkout",
                               "--path", str(self.work), "--", "/bin/echo", "admitted"],
                              env=env, capture_output=True, text=True, timeout=60)

    def test_short_disk_runs_collector_once_then_admits(self):
        result = self.admit(self.collector(frees_space=True))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "admitted")
        calls = self.marker.read_text().splitlines()
        self.assertEqual(len(calls), 1)
        free, needed = map(int, calls[0].split())
        self.assertLess(free, needed)

    def test_still_short_after_reclaim_blocks_without_looping(self):
        result = self.admit(self.collector(frees_space=False))
        self.assertEqual(result.returncode, 75)
        self.assertIn("build admission blocked", result.stderr)
        self.assertEqual(len(self.marker.read_text().splitlines()), 1)

    def test_empty_setting_disables_reclaim(self):
        result = self.admit("")
        self.assertEqual(result.returncode, 75)
        self.assertFalse(self.marker.exists())


class ManagedSlots(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="jcode-admission-slots-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.home, self.target = self.root / "home", self.root / "test-target"
        self.slots = self.target / "justrust-slots"
        self.slots.mkdir(parents=True)
        self.built = self.root / "cargo-started"
        self.now = time.time() + 3600  # Fixture creation is stale without changing ctime.

    def slot(self, number):
        slot = self.slots / str(number)
        (slot / "debug").mkdir(parents=True)
        (slot / "debug/object.o").write_bytes(b"stale build output")
        (slot / "debug/.cargo-lock").touch()
        slot.with_suffix(".lock").touch()
        slot.with_suffix(".json").write_text(json.dumps({"owner": "fixture", "last_used": self.now - 3600}))
        return slot

    def admit(self, free, *, reclaimed_slot=None, dry_run=False):
        source = """
import pathlib, runpy, sys
helper, free, now, removed, *args = sys.argv[1:]
def probe(paths):
    return 64 * 1024**3 if removed and not pathlib.Path(removed).exists() else int(free)
sys.exit(runpy.run_path(helper)['main'](args, probe, lambda: float(now)))
"""
        env = {key: value for key, value in os.environ.items() if not key.startswith("JCODE_")}
        env.update(HOME=str(self.home), TMPDIR=str(self.root), CARGO_HOME=str(self.home / ".cargo"),
                   RUSTUP_HOME=str(self.home / ".rustup"), SCCACHE_DIR="", XDG_CACHE_HOME="")
        flags = ["--dry-run"] if dry_run else []
        return subprocess.run([sys.executable, "-c", source, ADMISSION, str(free), str(self.now),
                               str(reclaimed_slot or ""), "--owner", "fixture", "--path", self.target,
                               *flags, "--", "/usr/bin/touch", self.built],
                              env=env, capture_output=True, text=True, timeout=30)

    def test_enough_space_runs_build_without_sweep(self):
        slot = self.slot(0)
        result = self.admit(64 * GIB)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stderr, "")
        self.assertTrue(self.built.exists())
        self.assertTrue(slot.exists())

    @unittest.skipUnless(shutil.which("lsof"), "requires lsof to verify open descriptors")
    def test_short_disk_reclaims_stale_slot_and_runs_build(self):
        slot = self.slot(0)
        unrelated = self.root / "another-worktree"
        unrelated.mkdir()
        (slot / "outside").symlink_to(unrelated, target_is_directory=True)
        result = self.admit(30 * GIB, reclaimed_slot=slot)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"removed {slot}", result.stderr)
        self.assertFalse(slot.exists())
        self.assertTrue(slot.with_suffix(".lock").exists())
        self.assertTrue(unrelated.exists())
        self.assertTrue(self.built.exists())

    def test_still_short_refuses_without_starting_build(self):
        result = self.admit(30 * GIB)
        self.assertEqual(result.returncode, 75, result.stderr)
        self.assertEqual(len(result.stderr.splitlines()), 1)
        for text in ("30.00 GiB free", "40.00 GiB needed", "Active leases: none", str(self.target)):
            self.assertIn(text, result.stderr)
        self.assertFalse(self.built.exists())

    def test_live_justrust_or_cargo_lock_and_recent_writes_are_kept(self):
        active_slot, active_cargo, recent = (self.slot(n) for n in range(3))
        obj = recent / "debug/object.o"
        os.utime(obj, (self.now, self.now))
        with active_slot.with_suffix(".lock").open("r+b") as justrust, (
            active_cargo / "debug/.cargo-lock"
        ).open("r+b") as cargo:
            fcntl.flock(justrust, fcntl.LOCK_EX)
            fcntl.flock(cargo, fcntl.LOCK_EX)
            result = self.admit(30 * GIB)
        self.assertEqual(result.returncode, 75, result.stderr)
        for text in ("live justrust lock", "live Cargo lock", "recent write"):
            self.assertIn(text, result.stderr)
        for path in (active_slot, active_cargo, recent):
            self.assertTrue(path.exists())
        self.assertFalse(self.built.exists())

    @unittest.skipUnless(shutil.which("lsof"), "requires lsof to verify open descriptors")
    def test_live_open_file_without_a_lock_is_kept(self):
        slot = self.slot(0)
        script = "import sys; f = open(sys.argv[1]); print('ready', flush=True); sys.stdin.read()"
        with subprocess.Popen([sys.executable, "-c", script, slot / "debug/object.o"],
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as process:
            self.assertEqual(process.stdout.readline().strip(), "ready")
            try:
                result = self.admit(30 * GIB)
            finally:
                process.stdin.close()
        self.assertEqual(result.returncode, 75, result.stderr)
        self.assertIn("files held by a live process", result.stderr)
        self.assertTrue(slot.exists())

    @unittest.skipUnless(shutil.which("lsof"), "requires lsof to verify open descriptors")
    def test_dry_run_shows_budget_and_candidates_without_deleting_or_building(self):
        slot = self.slot(0)
        result = self.admit(30 * GIB, dry_run=True)
        self.assertEqual(result.returncode, 75, result.stderr)
        self.assertIn("40.00 GiB needed", result.stderr)
        self.assertIn(f"would remove {slot}", result.stderr)
        self.assertTrue(slot.exists())
        self.assertFalse(self.built.exists())
        self.assertFalse(list(self.home.rglob("lease-*.json")))


if __name__ == "__main__":
    unittest.main()
