"""Warm budget regressions using Cargo metadata and private artifact fixtures."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
import zlib


ADMISSION = Path(__file__).with_name("build-admission.py").resolve()
@unittest.skipUnless(shutil.which("cargo"), "requires Cargo metadata")
class CargoWarmBudget(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="admission-warm-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.env = {k: os.environ[k] for k in ("HOME", "PATH", "RUSTUP_HOME") if k in os.environ}
        self.env["RUSTUP_HOME"] = self.env.get("RUSTUP_HOME", str(Path.home() / ".rustup"))
        self.env.update(HOME=str(self.root / "home"), CARGO_HOME=str(self.root / "cargo-home"),
                        TMPDIR=str(self.root), RUSTUP_AUTO_INSTALL="0", CARGO_NET_OFFLINE="true",
                        JUSTRUST_BUILD_ADMISSION=str(ADMISSION), JUSTRUST_TOOLCHAIN="system",
                        JUSTRUST_DISABLE="1", JUSTRUST_REMOTE="off", JUSTRUST_NO_UPDATE="1",
                        JCODE_BUILD_RECLAIM="", REAL_CARGO=shutil.which("cargo"))
        state = self.root / "home/.local/state/jcode/build-admission"
        state.mkdir(mode=0o700, parents=True)
        (state / "policy.json").write_text('{"max_load_1m":0,"min_available_memory":0}')
        wrapper = self.root / "fixture-cargo"
        wrapper.write_text('''#!/bin/sh
case "$1" in metadata|-Vv) exec "$REAL_CARGO" "$@";; esac
test -n "$JCODE_BUILD_LEASE_FD" && test -r "/dev/fd/$JCODE_BUILD_LEASE_FD" || exit 90
if [ -n "${FIXTURE_LOCK:-}" ]; then printf '%s\n' "$FIXTURE_LOCK" > Cargo.lock; fi
exit "${FIXTURE_EXIT:-0}"
''')
        wrapper.chmod(0o755)
        self.cargo = str(wrapper)
        self.put("Cargo.toml", '[workspace]\nmembers = ["sample", "second"]\nresolver = "2"\n')
        for member in ("sample", "second"):
            self.put(f"{member}/Cargo.toml", f'''[package]
name = "{member}"
version = "0.1.0"
edition = "2021"
[lib]
doctest = false
[features]
default = ["first"]
first = []
alternate = []
''')
            self.put(f"{member}/src/lib.rs", "pub fn value() -> u32 { 42 }\n")
        for target in ("src/bin/first", "src/bin/other", "examples/other", "benches/other", "tests/other"):
            self.put(f"sample/{target}.rs", "fn main() {}\n")

    def put(self, name, text):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def artifacts(self, modes, *, package="sample", profile="debug", native=False, codegen=True, features=None):
        for i, (mode, kind, name) in enumerate(modes):
            digest = f"{i:08x}{(zlib.crc32(f'{mode}-{kind}-{name}'.encode())):08x}"
            marker = f"{'test-' if mode == 'harness' else ''}{kind}-{name}"
            if native:
                unit = f"{profile}/build/{package}/{digest}"
                fingerprints, output = f"{unit}/fingerprint", f"{unit}/out"
            else:
                fingerprints = f"{profile}/.fingerprint/{package}-{digest}"
                output = f"{profile}/{'examples' if kind == 'example' else 'deps'}"
            self.put(f"target/{fingerprints}/{marker}", digest)
            self.put(f"target/{fingerprints}/{marker}.json", json.dumps({
                "features": json.dumps(features if features is not None else ["default", "first"]),
                "rustc": 42,
                "profile": 101,
            }))
            stem = f"{name.replace('-', '_')}-{digest}"
            if mode == "normal" and kind == "lib":
                self.put(f"target/{output}/lib{stem}.{'rlib' if codegen else 'rmeta'}", "artifact")
            else:
                self.put(f"target/{output}/{stem}", "artifact")
                (self.root / f"target/{output}/{stem}").chmod(0o755)

    def command(self, args, preview):
        source = "import runpy,sys; sys.exit(runpy.run_path(sys.argv[1])['main'](sys.argv[2:], lambda _: 64*1024**3))"
        flags = ["--dry-run"] if preview else []
        return [sys.executable, "-c", source, ADMISSION, "--owner", "fixture",
                "--agent", "--cargo", *flags, "--", self.cargo, *args]

    def budget(self, args, expected, env=None):
        result = subprocess.run(self.command(args, preview=True), cwd=self.root,
                                env=self.env | (env or {}), text=True, capture_output=True, timeout=20)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(f"({expected})", result.stdout)

    def managed(self, args, env=None):
        # A fake Cargo front command records success using our seeded artifacts;
        # metadata and version queries are still answered by actual installed tools.
        result = subprocess.run(self.command(args, preview=False), cwd=self.root, env=self.env | (env or {}),
                                capture_output=True, text=True, timeout=20)
        self.assertEqual(result.returncode, int((env or {}).get("FIXTURE_EXIT", "0")), result.stderr)

    def test_context_changes_do_not_borrow_another_build(self):
        self.artifacts([("normal", "lib", "sample")])
        self.artifacts([("normal", "lib", "second")], package="second")
        args = ["check", "-p", "sample", "--lib"]
        self.managed(args)
        self.budget(args, "check_warm")
        for changes, env in (
            (["--profile", "test"], None), (["--profile", "other-profile"], None),
            (["-Falternate"], None), (["--features=alternate"], None),
            (["--no-default-features"], None), (["--all-features"], None),
            (["--target", "aarch64-apple-darwin"], None),
            ([], {"CARGO_BUILD_TARGET": "aarch64-apple-darwin"}),
            ([], {"RUSTC": "/nonexistent/other-rustc"}),
            ([], {"JUSTRUST_TOOLCHAIN": "1.99.987"}),
            ([], {"RUSTFLAGS": "--cfg other_configuration"}),
            (["-p", "second"], None), (["--workspace"], None),
            (["-p", "unknown"], None), (["--config", 'build.target="aarch64-apple-darwin"'], None),
        ):
            with self.subTest(changes=changes, env=env):
                self.budget([*args, *changes], "check_cold", env)
        self.budget(["check", "--lib"], "check_cold")
        self.budget(["check", "-p", "sample@0.9.0", "--lib"], "check_cold")
        self.put(".cargo/config.toml", '[build]\ntarget = "aarch64-apple-darwin"\n')
        self.budget(args, "check_cold")

    def test_only_successful_same_context_proves_warm(self):
        self.artifacts([("normal", "lib", "sample")], features=["alternate"])
        args = ["check", "-p", "sample", "--lib"]
        self.managed([*args, "--no-default-features", "-Falternate"])
        self.managed(args, {"FIXTURE_EXIT": "1"})
        self.budget(args, "check_cold")
        self.managed(args)
        self.budget(args, "check_warm")
        next((self.root / "target/debug/.fingerprint").glob("sample-*/lib-sample")).write_text("replaced")
        self.budget(args, "check_cold")

    def test_first_cargo_lock_is_recorded_after_the_build(self):
        self.artifacts([("normal", "lib", "sample")])
        args = ["check", "-p", "sample", "--lib"]
        self.budget(args, "check_cold")
        self.managed(args, {"FIXTURE_LOCK": "version = 4"})
        self.budget(args, "check_warm")
        self.put("Cargo.lock", "version = 3\n")
        self.budget(args, "check_cold")

    def test_test_targets_do_not_share_a_warm_claim(self):
        self.artifacts([("harness", "lib", "sample")])
        self.managed(["test", "-p", "sample", "--lib"])
        self.budget(["test", "-p", "sample", "--lib"], "test_warm")
        for selector in (["--bin", "other"], ["--test", "other"], ["--test=other"],
                         ["--bench", "other"], ["--example", "other"], ["--tests"],
                         ["--all-targets"], ["--doc"], []):
            with self.subTest(selector=selector):
                self.budget(["test", "-p", "sample", *selector], "test_cold")
        self.artifacts([("harness", "integration-test", "other"), ("normal", "lib", "sample"),
                        ("normal", "bin", "first"), ("normal", "bin", "other")])
        self.managed(["test", "-p", "sample", "--test", "other"])
        self.budget(["test", "-p", "sample", "--test", "other"], "test_warm")
        self.budget(["test", "-p", "sample", "--bench", "other"], "test_cold")
        for kind, option in (("bench", "--bench"), ("example", "--example"), ("bin", "--bin")):
            with self.subTest(option=option):
                self.artifacts([("harness", kind, "other")])
                args = ["test", "-p", "sample", option, "other"]
                self.managed(args)
                self.budget(args, "test_warm")

    def test_aggregate_claims_require_every_selected_target(self):
        self.artifacts([("harness", "lib", "sample"), ("harness", "bin", "first"),
                        ("harness", "bin", "other"), ("harness", "integration-test", "other"),
                        ("normal", "lib", "sample"), ("normal", "bin", "first"), ("normal", "bin", "other"),
                        ("normal", "example", "other")])
        for selector in ([], ["--tests"]):
            args = ["test", "-p", "sample", *selector]
            self.managed(args + ["--no-run"])
            self.budget(args, "test_warm")
        args = ["test", "-p", "sample", "--all-targets"]
        self.managed(args)
        self.budget(args, "test_cold")
        self.artifacts([("harness", "bench", "other"), ("harness", "example", "other")])
        self.managed(args)
        self.budget(args, "test_warm")

    def test_build_and_check_targets_do_not_share_a_warm_claim(self):
        for action in ("check", "build"):
            shutil.rmtree(self.root / "target", ignore_errors=True)
            self.artifacts([("normal", "lib", "sample")], codegen=action == "build", native=True)
            self.managed([action, "-p", "sample", "--lib"])
            self.budget([action, "-p", "sample", "--lib"], f"{action}_warm")
            for selector in (["--bin", "first"], ["--test", "other"], ["--bench", "other"],
                             ["--example", "other"], ["--tests"], ["--all-targets"], []):
                with self.subTest(action=action, selector=selector):
                    self.budget([action, "-p", "sample", *selector], f"{action}_cold")
            self.artifacts([("normal", "bin", "other")], native=True)
            self.managed([action, "-p", "sample", "--bin=other"])
            self.budget([action, "-p", "sample", "--bin=other"], f"{action}_warm")
            self.budget([action, "-p", "sample", "--bin", "first", "--bin", "other"], f"{action}_cold")
            self.artifacts([("normal", "bin", "first")], native=True)
            self.managed([action, "-p", "sample"])
            self.budget([action, "-p", "sample"], f"{action}_warm")


if __name__ == "__main__":
    unittest.main()
