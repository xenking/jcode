#!/usr/bin/env python3
"""Exercise stock Cargo and the real macOS packaging entry point, without network."""

import os
from pathlib import Path
import platform
import json
import runpy
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
ADMISSION = ROOT / "scripts/build-admission.py"


class HostAdmission(unittest.TestCase):
    def test_macos_admits_build_with_reclaimable_cache(self):
        # Reported rollout counters, with the file-backed count from a follow-up on the same Mac.
        stats = b"""Mach Virtual Memory Statistics: (page size of 16384 bytes)
Pages free:                                     7736.
Pages active:                                1226128.
Pages inactive:                              1171850.
Pages speculative:                             59803.
Pages wired down:                             410950.
Pages purgeable:                                 5375.
File-backed pages:                            662413.
"""
        functions = runpy.run_path(str(ADMISSION))["main"].__globals__
        policy = {"max_load_1m": 20, "min_available_memory": 4 * 1024**3,
                  "max_heavy_jobs": 2}
        with tempfile.TemporaryDirectory() as directory, patch.object(sys, "platform", "darwin"), \
             patch.object(os, "getloadavg", return_value=(2., 2., 2.)), \
             patch.dict(functions, bounded_output=lambda _: stats):
            self.assertGreater(functions["host_resources"]()[1], 8 * 1024**3)
            budgets = functions["reserve"](Path(directory), {}, "test", dry_run=True, policy=policy)
            self.assertIn("10.31 GiB available memory", budgets[0])

    def test_macos_blocks_build_with_low_reclaimable_memory(self):
        stats = b"""Mach Virtual Memory Statistics: (page size of 16384 bytes)
Pages free:                                     8000.
Pages inactive:                              1500000.
Pages speculative:                             30000.
Pages purgeable:                                 2000.
File-backed pages:                            240000.
"""
        functions = runpy.run_path(str(ADMISSION))["main"].__globals__
        policy = {"max_load_1m": 20, "min_available_memory": 4 * 1024**3,
                  "max_heavy_jobs": 2}
        with tempfile.TemporaryDirectory() as directory, patch.object(sys, "platform", "darwin"), \
             patch.object(os, "getloadavg", return_value=(2., 2., 2.)), \
             patch.dict(functions, bounded_output=lambda _: stats):
            with self.assertRaisesRegex(functions["HostBusy"], "3.81 GiB available memory, 4.00 GiB required"):
                functions["reserve"](Path(directory), {}, "test", dry_run=True, policy=policy)

    def test_host_pressure_waits_then_admits_or_blocks_without_reclaiming(self):
        functions = runpy.run_path(str(ADMISSION))["main"].__globals__
        policy = {"max_load_1m": 20, "min_available_memory": 4 * 1024**3,
                  "max_heavy_jobs": 2}
        with tempfile.TemporaryDirectory() as directory:
            state = Path(directory)
            for sample, message in (((21.5, 8 * 1024**3), "load average"),
                                    ((2., 3 * 1024**3), "available memory")):
                with self.subTest(message=message), patch.dict(os.environ, JCODE_BUILD_WAIT_SECONDS="1"):
                    def reserve_once():
                        return functions["reserve"](state, {}, "test", dry_run=True, policy=policy)

                    def no_reclaim(_):
                        self.fail("host pressure must not trigger disk reclamation")

                    with patch.dict(functions, host_resources=lambda: sample):
                        with self.assertRaisesRegex(functions["Blocked"], message):
                            functions["admit"]("test", True, reserve_once, no_reclaim)
                        with self.assertRaisesRegex(functions["Blocked"], f"wait timed out.*{message}"):
                            functions["admit"]("test", False, reserve_once, no_reclaim)
                    samples = iter((sample, (2., 8 * 1024**3)))
                    with patch.dict(functions, host_resources=lambda: next(samples)):
                        functions["admit"]("test", False, reserve_once, no_reclaim)

    def test_heavy_job_cap_survives_distinct_targets_and_releases_on_exit(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            state = root / ".local/state/jcode/build-admission"
            state.mkdir(mode=0o700, parents=True)
            (state / "policy.json").write_text(json.dumps({
                "floor": 0, "dev": 0, "aux_floor": 0, "aux": 0,
                "max_load_1m": 0, "min_available_memory": 0, "max_heavy_jobs": 2,
            }))
            env = dict(os.environ, HOME=directory, JCODE_BUILD_WAIT_SECONDS="1")
            for key in ("JCODE_BUILD_LEASE_FD", "JCODE_BUILD_MIN_FREE_GIB"):
                env.pop(key, None)

            def command(owner, *args):
                return [sys.executable, str(ADMISSION), "--owner", owner,
                        "--path", str(root / owner), "--", *args]

            def hold(owner):
                return subprocess.Popen(command(owner, sys.executable, "-u", "-c",
                                                "import time; print('ready'); time.sleep(60)"),
                                        env=env, stdout=subprocess.PIPE, text=True)

            holders = [hold("one"), hold("two")]
            try:
                for holder in holders:
                    self.assertEqual(holder.stdout.readline().strip(), "ready")
                run = command("three", sys.executable, "-c", "print('admitted')")
                blocked = subprocess.run(run, env=env, capture_output=True, text=True, timeout=10)
                self.assertEqual(blocked.returncode, 75, blocked.stderr)
                self.assertIn("2 of 2 heavy build jobs", blocked.stderr)
                self.assertIn("wait timed out", blocked.stderr)
                self.assertNotIn("admitted", blocked.stdout)
                holders[0].terminate()
                holders[0].wait(timeout=5)
                admitted = subprocess.run(run, env=env, capture_output=True, text=True, timeout=10)
                self.assertEqual(admitted.returncode, 0, admitted.stderr)
                self.assertIn("admitted", admitted.stdout)
            finally:
                for holder in holders:
                    if holder.poll() is None:
                        holder.terminate()
                    holder.wait(timeout=5)
                    holder.stdout.close()


def desktop_package_path():
    if override := os.environ.get("JCODE_TEST_DESKTOP_PACKAGE"):
        return Path(override).resolve(strict=True)
    relative = Path("jcode-desktop/scripts/package-macos.sh")
    sibling = ROOT.parent / relative
    if sibling.is_file():
        return sibling
    common = subprocess.run(["git", "rev-parse", "--path-format=absolute", "--git-common-dir"],
                            cwd=ROOT, capture_output=True, text=True, check=False)
    if common.returncode == 0:
        candidate = Path(common.stdout.strip()).parent.parent / relative
        if candidate.is_file():
            return candidate
    return None


class BuildAdmission(unittest.TestCase):
    def test_entrypoints_share_reapable_lease(self):
        if sys.platform != "darwin":
            self.skipTest("macOS packaging entry point")
        desktop_package = desktop_package_path()
        if desktop_package is None:
            self.skipTest("Desktop packaging script not found; set JCODE_TEST_DESKTOP_PACKAGE")
        rustup = shutil.which("rustup")
        cargo = subprocess.check_output([rustup, "which", "cargo"], text=True).strip()
        rustc = subprocess.check_output([rustup, "which", "rustc"], text=True).strip()
        with tempfile.TemporaryDirectory(prefix="jcode-admission-") as temp:
            temp = Path(temp)
            home, tools, cli, desktop, tmp = (temp / name for name in (
                "home", "tools", "jcode", "desktop", "tmp",
            ))
            for directory in (home, tools, cli, desktop, tmp):
                directory.mkdir()
            policy = home / ".local/state/jcode/build-admission/policy.json"
            policy.parent.mkdir(mode=0o700, parents=True)
            # Each invocation fits. A second would violate the shared floor.
            free = os.statvfs(temp).f_bavail * os.statvfs(temp).f_frsize
            margin = free // 10
            claim = free // 2 - margin
            floor = 3 * margin
            policy.write_text(
                f'{{"floor":{floor},"dev":{claim},"desktop":{claim},"release":{claim},'
                f'"agent_floor":{floor},"check_cold":{claim},"aux_floor":0,"aux":0,'
                '"max_load_1m":0,"min_available_memory":0}'
            )

            def put(path, text, executable=False):
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(text)
                if executable:
                    path.chmod(0o755)

            for project, name, binary in ((cli, "jcode-harness-api-server", "jcode"),
                                          (desktop, "desktop", "jcode-desktop")):
                put(project / "Cargo.toml", f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2024"\n'
                    f'[[bin]]\nname = "{binary}"\npath = "src/main.rs"\n'
                    + ('[[bin]]\nname = "jcode-harness-api-bridge"\npath = "src/bridge.rs"\n'
                       if project == cli else ''))
                put(project / "src/main.rs", "fn main() {}\n")
            put(cli / "src/bridge.rs", "fn main() {}\n")
            put(cli / "build.rs", '''
use std::{env, fs, path::Path, thread, time::Duration};

fn main() {
    let Ok(hold) = env::var("FIXTURE_HOLD") else { return };
    let root = Path::new(&hold);
    if let Ok(fd) = env::var("JCODE_BUILD_LEASE_FD") {
        assert!(fs::metadata(format!("/dev/fd/{fd}")).is_ok());
    }
    fs::write(root.join("child"), std::process::id().to_string()).unwrap();
    while !root.join("release").exists() {
        thread::sleep(Duration::from_millis(50));
    }
}
''')
            (cli / "scripts").mkdir()
            (cli / "scripts/build-admission.py").symlink_to(ROOT / "scripts/build-admission.py")
            package = desktop / "scripts/package-macos.sh"
            package.parent.mkdir()
            shutil.copyfile(desktop_package, package)
            package.chmod(0o755)
            put(desktop / "scripts/apple-network-retry.sh", "apple_network_retry() { \"$@\"; }\n")
            put(desktop / "scripts/fetch-sparkle.sh", '#!/bin/sh\nmkdir -p "$1/Sparkle.framework"\n', True)
            put(desktop / "scripts/render-macos-plist.py", "", True)
            put(desktop / "scripts/verify-macos-package.sh", "#!/bin/sh\nexit 0\n", True)
            put(desktop / "packaging/macos/Jcode.entitlements", "")
            for name in ("rustup", "codesign", "iconutil", "sips", "xcrun"):
                put(tools / name, "#!/bin/sh\nexit 0\n", True)
            put(tools / "lipo", '#!/bin/sh\ncp "$2" "$4"\n', True)
            put(tools / "ditto", '#!/bin/sh\nif [ "$1" = -c ]; then : >"$6"; else cp -R "$1" "$2"; fi\n', True)
            put(tools / "hdiutil", '#!/bin/sh\nfor arg do output=$arg; done\n: >"$output"\n', True)
            put(tools / "cargo", f'''#!/bin/bash
            if [[ "$1" == check && -n "${{FIXTURE_HOLD:-}}" ]]; then
                echo "$$" > "$FIXTURE_HOLD/cargo"
            fi
            exec {shlex.quote(cargo)} "$@"
            ''', True)

            env = dict(os.environ, HOME=str(home), CARGO_HOME=str(home / ".cargo"),
                       CARGO_NET_OFFLINE="true", RUSTC=rustc, TMPDIR=str(tmp),
                       GITHUB_ACTIONS="", JCODE_REMOTE_CARGO="0", JCODE_RUST_ACTION_LOG="0",
                       JCODE_BUILD_WAIT_SECONDS="0",
                       JCODE_CARGO_GATE="off", JCODE_SCCACHE="off", SCCACHE_DISABLE="1",
                       JCODE_CARGO_NICE="0", JCODE_REPO=str(cli), PACKAGE_TARGETS=(
                           "aarch64" if platform.machine() == "arm64" else "x86_64"
                       ) + "-apple-darwin",
                       PATH=f"{tools}:{os.environ['PATH']}")
            for key in ("RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER", "CARGO_BUILD_BUILD_DIR",
                        "CARGO_BUILD_TARGET_DIR", "JCODE_BUILD_TMPDIR", "SPARKLE_ROOT",
                        "SPARKLE_ENV", "SPARKLE_PRIVATE_KEY", "SPARKLE_PUBLIC_KEY",
                        "APPLE_NOTARY_PROFILE", "APPLE_SIGNING_IDENTITY", "BASH_ENV",
                        "CARGO_TARGET_DIR", "JCODE_BUILD_LEASE_FD", "BASH_FUNC_cargo%%",
                        "JCODE_DEV_CARGO_SCRIPT", "JUSTRUST_BUILD_ADMISSION"):
                env.pop(key, None)
            dev_target, pkg_target, out = (temp / x for x in ("dev-target", "pkg-target", "out"))
            dev = [str(ROOT / "scripts/dev_cargo.sh"), "check", "--offline",
                   "--manifest-path", str(cli / "Cargo.toml"), "--target-dir", str(dev_target)]
            pack_env = dict(env, CARGO_TARGET_DIR=str(pkg_target), OUT_DIR=str(out))

            def run(command, cwd, run_env):
                return subprocess.run(command, cwd=cwd, env=run_env, capture_output=True,
                                      text=True, timeout=45, check=False)

            def assert_blocked(result):
                self.assertEqual(result.returncode, 75, result.stderr)
                for text in ("desktop-package", "dev_cargo", "floor=", str(pkg_target)):
                    self.assertIn(text, result.stderr)
                self.assertFalse(pkg_target.exists())
                self.assertFalse(out.exists())

            with (temp / "dev.log").open("w+") as log:
                proc = subprocess.Popen(dev, cwd=ROOT, env=dict(env, FIXTURE_HOLD=str(temp)),
                                        stdout=log, stderr=log, start_new_session=True)
                try:
                    for _ in range(160):
                        if (temp / "child").exists():
                            break
                        if proc.poll() is not None:
                            log.seek(0)
                            self.fail(log.read())
                        time.sleep(.05)
                    child = int((temp / "child").read_text())
                    cargo_pid = int((temp / "cargo").read_text())
                    assert_blocked(run([str(package)], desktop, pack_env))
                    metadata = run([str(ROOT / "scripts/dev_cargo.sh"), "metadata", "--offline",
                                    "--no-deps", "--format-version", "1", "--manifest-path",
                                    str(cli / "Cargo.toml")], ROOT, env)
                    self.assertEqual(metadata.returncode, 0, metadata.stderr)
                    proxy = temp / "proxy"
                    put(proxy / "justrust", "#!/bin/sh\necho routed-without-local-admission\n", True)
                    (proxy / "cargo").symlink_to("justrust")
                    routed = run(dev, ROOT, dict(env, PATH=f"{proxy}:{env['PATH']}",
                                                 JUSTRUST_REMOTE="force"))
                    self.assertEqual(routed.returncode, 0, routed.stderr)
                    self.assertIn("routed-without-local-admission", routed.stdout)
                    proc.kill()
                    proc.wait(timeout=5)
                    os.kill(child, 0)
                    os.kill(cargo_pid, 0)
                    assert_blocked(run([str(package)], desktop, pack_env))
                    (temp / "release").touch()
                    for _ in range(160):
                        if list(dev_target.rglob("*.rmeta")):
                            break
                        time.sleep(.05)
                    self.assertTrue(list(dev_target.rglob("*.rmeta")))
                    result = run([str(package)], desktop, pack_env)
                    self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                    self.assertTrue((out / "Jcode.app/Contents/MacOS/jcode-desktop").is_file())
                    self.assertTrue((out / "SHA256SUMS").is_file())

                    # The rollout binary embeds Python so it can build a CLI source
                    # revision that predates the standalone admission script.
                    helper = (ROOT / "scripts/build-admission.py").read_text()
                    (cli / "scripts/build-admission.py").unlink()
                    rollout_out, rollout_target = temp / "rollout-out", temp / "rollout-target"
                    rollout_env = dict(pack_env, OUT_DIR=str(rollout_out), CARGO_TARGET_DIR=str(rollout_target),
                                       JCODE_BUILD_ADMISSION_PYTHON=helper)
                    rollout_package = [sys.executable, "-c", helper, "--owner", "rollout-desktop",
                                       "--kind", "desktop", "--path", str(rollout_out),
                                       "--path", str(rollout_out / "sparkle"), "--workspace",
                                       str(desktop / "Cargo.toml"), "--workspace", str(cli / "Cargo.toml"),
                                       "--", str(package)]
                    result = run(rollout_package, desktop, rollout_env)
                    self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                    self.assertTrue((rollout_out / "Jcode.app/Contents/MacOS/jcode").is_file())

                    policy.write_text("{")
                    invalid_target = temp / "invalid-target"
                    failed = run(dev[:-1] + [str(invalid_target)], ROOT, env)
                    self.assertEqual(failed.returncode, 75, failed.stderr)
                    self.assertIn("build admission blocked", failed.stderr)
                    self.assertFalse(invalid_target.exists())
                finally:
                    try:
                        os.killpg(proc.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                    proc.wait(timeout=5)


if __name__ == "__main__":
    if len(sys.argv) > 1 and not sys.argv[1].startswith("-") and sys.argv[1].endswith(".sh"):
        os.environ["JCODE_TEST_DESKTOP_PACKAGE"] = sys.argv.pop(1)
    unittest.main()
