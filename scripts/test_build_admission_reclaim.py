#!/usr/bin/env python3
"""Admission reclaims build litter once when the disk is short, then retries."""

import json
import fcntl
import os
from pathlib import Path
import runpy
import select
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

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

    def admit(self, reclaim, owner="test"):
        env = {**os.environ, "HOME": str(self.home), "JCODE_BUILD_RECLAIM": reclaim,
               "JCODE_BUILD_WAIT_SECONDS": "0"}
        env.pop("JCODE_BUILD_LEASE_FD", None)
        env.pop("JCODE_HOME", None)
        if reclaim is None:
            env.pop("JCODE_BUILD_RECLAIM")
        fixture = ("import pathlib, runpy, sys; "
                   "sys.exit(runpy.run_path(sys.argv[1])['main'](sys.argv[3:], roots={pathlib.Path(sys.argv[2])}))")
        return subprocess.run([sys.executable, "-c", fixture, ADMISSION, self.temp.name,
                               "--owner", owner, "--kind", "checkout",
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

    def test_rollout_does_not_run_legacy_machine_collector(self):
        guard = self.home / ".local/bin/rust-disk-gc"
        guard.parent.mkdir()
        guard.write_text(f'#!/bin/sh\nprintf "%s\\n" "$@" > "{self.marker}"\n'
                         f'printf \'{{"floor":0,"checkout":0}}\' > "{self.state / "policy.json"}"\n')
        guard.chmod(0o755)
        result = self.admit(None, "rollout-checkout")
        self.assertEqual(result.returncode, 75, result.stderr)
        self.assertFalse(self.marker.exists())


class DiskHygiene(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory(prefix="disk-hygiene-fixture-")
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name).resolve()
        self.home = self.root / "home"
        self.home.mkdir()
        self.tmp = self.root / "tmp"
        self.tmp.mkdir()
        self.main = runpy.run_path(str(ADMISSION))["main"]

    def target(self, name, *, merged=False):
        tree = self.home / ".jcode/wt" / name / "checkout"
        tree.mkdir(parents=True)
        def git(*args):
            subprocess.run(["git", "-C", tree, *args], capture_output=True, check=True)
        git("init", "-q")
        (tree / ".gitignore").write_text("/target*\n")
        (tree / "source.rs").write_text("untouched")
        git("add", ".")
        git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid", "commit", "-qm", "base")
        if merged:
            git("update-ref", "refs/remotes/origin/master", "HEAD")
            git("symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/master")
        target = tree / "target-test"
        (target / "debug/deps").mkdir(parents=True)
        (target / ".rustc_info.json").write_text("{}")
        (target / "debug/deps/libfixture.rlib").write_bytes(b"artifact")
        return target

    def temp(self, name, *, marked=True):
        path = self.tmp / name
        path.mkdir(mode=0o700)
        if marked:
            (path / ".jcode-verify-disposable").write_text("jcode-verify-v1\n")
        return path

    def reclaim(self, seconds, *args):
        with patch.dict(os.environ, HOME=str(self.home), JCODE_HOME=str(self.home / ".jcode")):
            return self.main(["--reclaim", *args], now=lambda: time.time() + seconds, roots={self.tmp})

    def test_dry_run_then_apply_preserve_source_unmarked_tmp_and_live_worktree(self):
        merged = self.target("merged", merged=True)
        idle = self.target("idle")
        live = self.target("live", merged=True)
        source = self.target("source", merged=True)
        (source / "debug/Cargo.toml").write_text("source manifest")
        tracked = self.target("tracked", merged=True)
        subprocess.run(["git", "-C", tracked.parent, "add", "-f", "target-test/debug/deps/libfixture.rlib"], check=True)
        marked = self.temp("jwr-abcdefgh")
        unknown = self.temp("jv-abcdefgh", marked=False)
        vw = self.temp("vw-abcdefgh", marked=False)
        for name in ("repo/.git", "runtime/data", "ctl", "tmp"):
            (vw / name).mkdir(parents=True)
        (vw / "runtime/jcode").touch()
        (vw / "repo/source.rs").write_text("untouched")
        shared = self.home / ".jcode/shared-build/target/debug"
        shared.mkdir(parents=True)
        outside = self.root / "outside"
        outside.mkdir()
        (merged / "debug/external").symlink_to(outside, target_is_directory=True)
        with subprocess.Popen(["sleep", "60"], cwd=live.parent) as child:
            try:
                self.assertEqual(self.reclaim(25 * 3600), 0)
                self.assertTrue(all(path.exists() for path in [merged, idle, marked, vw / "runtime"]))
                self.assertEqual(self.reclaim(25 * 3600, "--apply"), 0)
            finally:
                child.terminate()
        self.assertTrue(all(not path.exists() for path in [merged, idle, marked, vw / "runtime", vw / "tmp"]))
        for tree in [merged.parent, idle.parent, live.parent, source.parent]:
            self.assertEqual((tree / "source.rs").read_text(), "untouched")
        self.assertTrue(all(path.exists() for path in
                            [outside, shared, live, source, tracked, unknown, vw / "repo/source.rs"]))

    def test_recent_unmerged_and_marked_verify_are_retained(self):
        recent = self.target("recent")
        marked = self.temp("jv-11111111")
        self.assertEqual(self.reclaim(0, "--apply"), 0)
        self.assertTrue(recent.exists())
        self.assertTrue(marked.exists())

    def test_reclaims_idle_checkout_profiles_but_not_live_or_unrecognized_paths(self):
        shared = self.root / "custom home/shared-build/checkouts"
        idle = shared / ("a" * 64) / "target"
        occupied = shared / ("b" * 64) / "target"
        unrecognized = shared / "not-a-namespace" / "target"
        for target in (idle, occupied, unrecognized):
            profile = target / "aarch64-apple-darwin/release"
            profile.mkdir(parents=True)
            (profile / ".cargo-lock").touch()
        source = idle / "debug"
        source.mkdir()
        (source / ".cargo-lock").touch()
        (source / "Cargo.toml").touch()
        with patch.dict(os.environ, HOME=str(self.home), JCODE_HOME=str(shared.parent.parent)):
            now = lambda: time.time() + 25 * 3600
            self.assertEqual(self.main(["--reclaim"], now=now, roots={self.tmp}), 0)
            self.assertTrue((idle / "aarch64-apple-darwin/release").is_dir())
            with subprocess.Popen(["sleep", "60"], cwd=occupied) as child:
                try:
                    self.assertEqual(self.main(["--reclaim", "--apply"], now=now, roots={self.tmp}), 0)
                finally:
                    child.terminate()
        self.assertFalse((idle / "aarch64-apple-darwin/release").exists())
        self.assertTrue((occupied / "aarch64-apple-darwin/release").is_dir())
        self.assertTrue((unrecognized / "aarch64-apple-darwin/release").is_dir())
        self.assertTrue((source / "Cargo.toml").is_file())

    def test_lease_protects_merged_target_even_before_a_process_opens_it(self):
        merged = self.target("reserved", merged=True)
        code = ("import runpy, sys; "
                "sys.exit(runpy.run_path(sys.argv[1])['main'](sys.argv[2:], lambda _: 100 * 1024**3, roots=set()))")
        argv = [sys.executable, "-c", code, str(ADMISSION), "--owner", "fixture", "--kind", "checkout",
                "--path", merged, "--", "/bin/sh", "-c", "echo ready; read _"]
        env = {k: v for k, v in os.environ.items() if not k.startswith("JCODE_BUILD_")}
        env["HOME"] = str(self.home)
        with subprocess.Popen(argv, env=env, cwd=self.root, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE, text=True) as child:
            try:
                self.assertTrue(select.select([child.stdout], [], [], 5)[0], "no ready signal")
                self.assertEqual(child.stdout.readline().strip(), "ready")
                self.assertEqual(self.reclaim(25 * 3600, "--apply"), 0)
                self.assertTrue(merged.exists())
            finally:
                child.communicate("release\n", timeout=5)

    def test_mount_and_changed_artifact_root_are_kept(self):
        mounted = self.target("mounted", merged=True)
        ismount = os.path.ismount
        with patch.object(os.path, "ismount", side_effect=lambda p: p == mounted or ismount(p)):
            self.assertEqual(self.reclaim(0, "--apply"), 0)
        self.assertTrue(mounted.exists())
        identity = mounted.lstat()
        mounted.rename(mounted.with_name("original"))
        mounted.mkdir()
        (mounted / "source.txt").write_text("leave intact")
        module = self.main.__globals__
        with self.assertRaisesRegex(module["Blocked"], "changed after inspection"):
            module["remove_artifact"](mounted, identity)
        self.assertEqual((mounted / "source.txt").read_text(), "leave intact")

    def test_cargo_target_environment_protects_worktree_before_first_open(self):
        target = self.target("external-build", merged=True)
        cargo = self.root / "cargo-synthetic"
        cargo.symlink_to("/bin/sh")
        command = [cargo, "-c", "echo ready; read _"]
        with subprocess.Popen(command, cwd=self.root, env={"CARGO_TARGET_DIR": str(target)},
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as child:
            try:
                self.assertTrue(select.select([child.stdout], [], [], 5)[0], "no ready signal")
                self.assertEqual(child.stdout.readline().strip(), "ready")
                self.assertIn(f"pid {child.pid}", self.main.__globals__["live_user"](target.parent) or "")
                self.assertEqual(self.reclaim(0, "--apply"), 0)
                self.assertTrue(target.exists())
            finally:
                child.terminate()

    def test_explicit_headroom_does_not_collect_on_healthy_paths(self):
        full, roomy = self.root / "full", self.root / "roomy"
        full.mkdir()
        roomy.mkdir()
        def probe_free(paths):
            return min(29 if path == full else 95 for path in paths) * GIB
        def observe(short, *_):
            self.assertEqual(list(short.paths.values()), [full])
            return ["fixture"]
        with patch.dict(self.main.__globals__, reclaim=observe):
            self.assertEqual(self.main(["--reclaim", "--need-free-gib", "30",
                                        "--path", str(roomy), "--path", str(full)], probe_free, roots=set()), 0)


class ManagedSlots(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="jcode-admission-slots-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.home, self.target = self.root / "home", self.root / "test-target"
        state = self.home / ".local/state/jcode/build-admission"
        state.mkdir(mode=0o700, parents=True)
        (state / "policy.json").write_text('{"max_load_1m":0,"min_available_memory":0}')
        self.slots = self.target / "justrust-slots"
        self.slots.mkdir(parents=True)
        self.built = self.root / "cargo-started"
        self.now = time.time() + 3600  # Fixture creation is stale without changing ctime.
        self.artifact(self.root / "Cargo.toml")
        metadata = {"packages": [], "workspace_members": [], "workspace_root": str(self.root)}
        for package in ("small", "app-core", "jcode", "legacy", "unit"):
            metadata["workspace_members"].append(package)
            metadata["packages"].append({"id": package, "name": package,
                                         "manifest_path": str(self.root / "Cargo.toml"), "targets": [{
                "name": package if package == "jcode" else package.replace("-", "_"),
                "kind": ["bin" if package == "jcode" else "lib"], "test": True, "doctest": False,
            }]})
        fake_cargo = self.root / "fixture-cargo"
        fake_cargo.write_text(f"#!/bin/sh\nif [ \"$1\" = '-Vv' ]; then echo 'cargo fixture'; else\n"
                              f"printf '%s\\n' '{json.dumps(metadata)}'\nfi\n")
        fake_cargo.chmod(0o755)
        self.fake_cargo = fake_cargo
        self.fake_rustc = self.root / "fixture-rustc"
        self.fake_rustc.write_text("#!/bin/sh\necho 'rustc fixture'\n")
        self.fake_rustc.chmod(0o755)
        self.fixture_build = self.root / "fixture-build"
        self.fixture_build.write_text('#!/bin/sh\ncase "$1" in\n'
                                      'hold) echo ready; read _;;\n'
                                      'touch) /usr/bin/touch "$2";;\n'
                                      'esac\n')
        self.fixture_build.chmod(0o755)

    def slot(self, number):
        slot = self.slots / str(number)
        (slot / "debug").mkdir(parents=True)
        (slot / "debug/object.o").write_bytes(b"stale build output")
        (slot / "debug/.cargo-lock").touch()
        slot.with_suffix(".lock").touch()
        slot.with_suffix(".json").write_text(json.dumps({"owner": "fixture", "last_used": self.now - 3600}))
        return slot

    def probe_command(self, free, *, reclaimed_slot=None, dry_run=False, agent_args=(), owner="fixture",
                      command=None, wait=0):
        source = """
import os, pathlib, runpy, sys
helper, free, now, removed, *args = sys.argv[1:]
def probe(paths):
    return 64 * 1024**3 if removed and not pathlib.Path(removed).exists() else int(free)
sys.exit(runpy.run_path(helper)['main'](args, probe, lambda: float(now), {pathlib.Path(os.environ['TMPDIR'])}))
"""
        env = {key: value for key, value in os.environ.items()
               if not key.startswith("JCODE_") and key != "JUSTRUST_DEPCACHE_MAX"}
        env.update(HOME=str(self.home), TMPDIR=str(self.root), CARGO_HOME=str(self.home / ".cargo"),
                   RUSTUP_HOME=str(self.home / ".rustup"), SCCACHE_DIR="", XDG_CACHE_HOME="",
                   JCODE_BUILD_WAIT_SECONDS=str(wait), JUSTRUST_REAL_CARGO=str(self.fake_cargo),
                   JUSTRUST_TOOLCHAIN="system", RUSTC=str(self.fake_rustc))
        flags = ["--dry-run"] if dry_run else []
        flags.extend(f"--agent-arg={arg}" for arg in agent_args)
        return ([sys.executable, "-c", source, ADMISSION, str(free), str(self.now),
                 str(reclaimed_slot or ""), "--owner", owner, "--path", self.target, "--agent", *flags,
                 "--", *(command or [self.fixture_build, "touch", self.built])], env)

    def admit(self, free, **kwargs):
        cmd, env = self.probe_command(free, **kwargs)
        return subprocess.run(cmd, env=env, cwd=self.root, capture_output=True, text=True, timeout=30)

    def test_enough_space_runs_build_without_sweep(self):
        slot = self.slot(0)
        result = self.admit(64 * GIB)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("build admission warning", result.stderr)
        self.assertTrue(self.built.exists())
        self.assertTrue(slot.exists())

    @unittest.skipUnless(shutil.which("lsof"), "requires lsof to verify open descriptors")
    def test_short_disk_reclaims_stale_slot_and_runs_build(self):
        slot = self.slot(0)
        unrelated = self.root / "another-worktree"
        unrelated.mkdir()
        (slot / "outside").symlink_to(unrelated, target_is_directory=True)
        result = self.admit(20 * GIB, reclaimed_slot=slot)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"removed {slot}", result.stderr)
        self.assertFalse(slot.exists())
        self.assertTrue(slot.with_suffix(".lock").exists())
        self.assertTrue(unrelated.exists())
        self.assertTrue(self.built.exists())

    def test_cache_cap_scales_and_warning_threshold_is_visible(self):
        command = ["/bin/sh", "-c", 'printf "%s\\n" "$JUSTRUST_DEPCACHE_MAX"']
        for free in (40, 80, 120):
            with self.subTest(free=free):
                result = self.admit(free * GIB, command=command)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout.strip(), str(free * GIB // 4))
                self.assertEqual("build admission warning" in result.stderr, free < 80)

    def test_still_short_refuses_without_starting_build(self):
        result = self.admit(20 * GIB)
        self.assertEqual(result.returncode, 75, result.stderr)
        self.assertEqual(len(result.stderr.splitlines()), 2)
        for text in ("20.00 GiB free", "28.00 GiB needed", "Active leases: none", str(self.target)):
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
            result = self.admit(20 * GIB)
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
                result = self.admit(20 * GIB)
            finally:
                process.stdin.close()
        self.assertEqual(result.returncode, 75, result.stderr)
        self.assertIn("files held by a live process", result.stderr)
        self.assertTrue(slot.exists())

    @unittest.skipUnless(shutil.which("lsof"), "requires lsof to verify open descriptors")
    def test_dry_run_shows_budget_and_candidates_without_deleting_or_building(self):
        slot = self.slot(0)
        result = self.admit(20 * GIB, dry_run=True)
        self.assertEqual(result.returncode, 75, result.stderr)
        self.assertIn("28.00 GiB needed", result.stderr)
        self.assertIn(f"would remove {slot}", result.stderr)
        self.assertTrue(slot.exists())
        self.assertFalse(self.built.exists())
        self.assertFalse(list(self.home.rglob("lease-*.json")))

    def launch(self, free, **kwargs):
        argv, env = self.probe_command(free, **kwargs)
        child = subprocess.Popen(argv, env=env, cwd=self.root, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                 stderr=subprocess.PIPE, text=True)
        self.addCleanup(child.__exit__, None, None, None)
        self.addCleanup(lambda: child.poll() is None and child.kill())
        return child

    def hold(self, free, **kwargs):
        command = [self.fixture_build, "hold"]
        child = self.launch(free, command=command, **kwargs)
        self.assertTrue(select.select([child.stdout], [], [], 5)[0], "holder did not start")
        self.assertEqual(child.stdout.readline().strip(), "ready")
        return child

    def warm(self, args):
        completed = self.admit(64 * GIB, agent_args=args)
        self.assertEqual(completed.returncode, 0, completed.stderr)
        self.built.unlink()

    def test_three_warm_agent_builds_are_admitted_at_40_gib(self):
        policy = self.home / ".local/state/jcode/build-admission/policy.json"
        policy.write_text('{"max_load_1m":0,"min_available_memory":0,"max_heavy_jobs":4}')
        workloads = [(["check", "-p", "small"], "debug/.fingerprint/small-0123456789abcdef/lib-small", "check_warm"),
                     (["test", "-p", "app-core"], "debug/build/app-core/hash/fingerprint/test-lib-app_core", "test_warm"),
                     (["build", "--profile", "selfdev", "-p", "jcode"], "selfdev/build/jcode/hash/fingerprint/bin-jcode", "selfdev_warm")]
        holders = []
        for n, (args, marker, kind) in enumerate(workloads):
            path = self.target / marker
            path.parent.mkdir(parents=True)
            path.write_text("successful-cargo-fingerprint")
            if kind != "check_warm":
                name = "app_core-hash" if kind == "test_warm" else "jcode"
                self.artifact(path.parent.parent / "out" / name, executable=True)
            if kind == "selfdev_warm":
                depfile = self.target / "selfdev/jcode.d"
                depfile.write_text("jcode: /some-other-worktree/Cargo.toml\n")
                cold = self.admit(40 * GIB, agent_args=args, dry_run=True)
                self.assertIn("(selfdev_cold)", cold.stdout)
                depfile.write_text(f"jcode: {self.root / 'Cargo.toml'}\n")
            self.warm(args)
            preview = self.admit(40 * GIB, agent_args=args, dry_run=True)
            self.assertIn(f"({kind})", preview.stdout)
            holders.append(self.hold(40 * GIB, agent_args=args, owner=f"warm-{n}"))
        for child in holders:
            _, stderr = child.communicate(input="release\n", timeout=5)
            self.assertEqual(child.returncode, 0, stderr)
            self.assertNotIn("waiting", stderr)

    def test_stock_fingerprint_uses_the_exact_package_name(self):
        fingerprints = self.target / "debug/.fingerprint"
        self.artifact(self.target / "debug/deps/jcode-0123456789abcdef", executable=True)
        for package, kind in (("jcode-app-core", "test_cold"), ("jcode", "test_warm")):
            unit = fingerprints / f"{package}-0123456789abcdef"
            unit.mkdir(parents=True)
            (unit / "test-bin-jcode").write_text("completed")
            args = ["test", "-p", "jcode", "--bin", "jcode"]
            self.warm(args)
            preview = self.admit(40 * GIB, agent_args=args, dry_run=True)
            self.assertEqual(preview.returncode, 0, preview.stderr)
            self.assertIn(f"({kind})", preview.stdout)

    def artifact(self, path, executable=False):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(b"fixture artifact")
        if executable:
            path.chmod(0o755)

    def test_check_outputs_are_not_codegen_evidence_in_either_layout(self):
        digest = "fedcba9876543210"
        for package, fingerprints, artifacts in (
            ("legacy", self.target / f"debug/.fingerprint/legacy-{digest}", self.target / "debug/deps"),
            ("unit", self.target / f"debug/build/unit/{digest}/fingerprint",
             self.target / f"debug/build/unit/{digest}/out"),
        ):
            with self.subTest(package=package):
                self.artifact(fingerprints / f"lib-{package}")
                self.artifact(artifacts / f"lib{package}-{digest}.rmeta")
                self.warm(["check", "-p", package])
                check = self.admit(40 * GIB, agent_args=["check", "-p", package], dry_run=True)
                self.assertIn("(check_warm)", check.stdout)
                for action in ("build", "test"):
                    preview = self.admit(40 * GIB, agent_args=[action, "-p", package], dry_run=True)
                    self.assertIn(f"({action}_cold)", preview.stdout)
                self.artifact(artifacts / f"lib{package}-{digest}.rlib")
                self.warm(["build", "-p", package])
                built = self.admit(40 * GIB, agent_args=["build", "-p", package], dry_run=True)
                self.assertIn("(build_warm)", built.stdout)
                self.artifact(fingerprints / f"test-lib-{package}")
                not_linked = self.admit(40 * GIB, agent_args=["test", "-p", package], dry_run=True)
                self.assertIn("(test_cold)", not_linked.stdout)
                self.artifact(artifacts / f"{package}-{digest}", executable=True)
                self.warm(["test", "-p", package])
                linked = self.admit(40 * GIB, agent_args=["test", "-p", package], dry_run=True)
                self.assertIn("(test_warm)", linked.stdout)

    def test_12_gib_refuses_a_cold_build_without_waiting(self):
        result = self.admit(12 * GIB, agent_args=["test", "-p", "app-core"], wait=3)
        self.assertEqual(result.returncode, 75, result.stderr)
        self.assertIn("12.00 GiB free", result.stderr)
        self.assertIn("test_cold", result.stderr)
        self.assertNotIn("waiting", result.stderr)
        self.assertFalse(self.built.exists())

    def test_waits_for_other_live_lease_then_runs_without_collecting(self):
        args = ["check", "-p", "cold"]
        holder = self.hold(16 * GIB, owner="live-holder", agent_args=args)
        waiting = self.launch(16 * GIB, owner="queued", agent_args=args, wait=5)
        self.assertTrue(select.select([waiting.stderr], [], [], 3)[0], "no waiting diagnostic")
        line = waiting.stderr.readline()
        self.assertIn("build admission warning", line)
        line = waiting.stderr.readline()
        self.assertIn("waiting up to 5s", line)
        self.assertIn("live-holder", line)
        self.assertFalse(self.built.exists())
        holder.communicate(input="release\n", timeout=5)
        _, rest = waiting.communicate(timeout=5)
        self.assertEqual(waiting.returncode, 0, line + rest)
        self.assertEqual(rest, "")
        self.assertTrue(self.built.exists())

    def test_wait_timeout_and_physical_shortfall_with_same_active_lease(self):
        args = ["check", "-p", "cold"]
        holder = self.hold(16 * GIB, owner="live-holder", agent_args=args)
        result = self.admit(16 * GIB, agent_args=args, wait=1)
        self.assertEqual(result.returncode, 75, result.stderr)
        self.assertEqual(result.stderr.count("waiting up to"), 1)
        self.assertIn("timed out after 1s", result.stderr)
        physical = self.admit(12 * GIB, agent_args=args, wait=1)
        self.assertEqual(physical.returncode, 75, physical.stderr)
        self.assertNotIn("waiting", physical.stderr)
        self.assertIn("live-holder", physical.stderr)
        self.assertFalse(self.built.exists())
        holder.communicate(input="release\n", timeout=5)


if __name__ == "__main__":
    unittest.main()
