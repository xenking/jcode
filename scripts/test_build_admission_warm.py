"""Warm budget regressions against Cargo's actual artifacts in private fixtures."""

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
                        JCODE_BUILD_RECLAIM="")
        self.cargo = shutil.which("cargo")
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

    def budget(self, args, expected, env=None):
        source = "import runpy,sys; sys.exit(runpy.run_path(sys.argv[1])['main'](sys.argv[2:], lambda _: 64*1024**3))"
        result = subprocess.run([sys.executable, "-c", source, ADMISSION, "--owner", "fixture",
                                 "--agent", "--cargo", "--dry-run", "--", self.cargo, *args],
                                cwd=self.root, env=self.env | (env or {}), text=True,
                                capture_output=True, timeout=20)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(f"({expected})", result.stdout)

    def test_test_targets_do_not_share_a_warm_claim(self):
        self.artifacts([("harness", "lib", "sample")])
        self.budget(["test", "-p", "sample", "--lib"], "test_warm")
        for selector in (["--bin", "other"], ["--test", "other"], ["--test=other"],
                         ["--bench", "other"], ["--example", "other"], ["--tests"],
                         ["--all-targets"], ["--doc"], []):
            with self.subTest(selector=selector):
                self.budget(["test", "-p", "sample", *selector], "test_cold")
        self.artifacts([("harness", "integration-test", "other"), ("normal", "lib", "sample"),
                        ("normal", "bin", "first"), ("normal", "bin", "other")])
        self.budget(["test", "-p", "sample", "--test", "other"], "test_warm")
        self.budget(["test", "-p", "sample", "--bench", "other"], "test_cold")

    def test_build_and_check_targets_do_not_share_a_warm_claim(self):
        for action in ("check", "build"):
            shutil.rmtree(self.root / "target", ignore_errors=True)
            self.artifacts([("normal", "lib", "sample")], codegen=action == "build", native=True)
            self.budget([action, "-p", "sample", "--lib"], f"{action}_warm")
            for selector in (["--bin", "first"], ["--test", "other"], ["--bench", "other"],
                             ["--example", "other"], ["--tests"], ["--all-targets"], []):
                with self.subTest(action=action, selector=selector):
                    self.budget([action, "-p", "sample", *selector], f"{action}_cold")
            self.artifacts([("normal", "bin", "other")], native=True)
            self.budget([action, "-p", "sample", "--bin=other"], f"{action}_warm")
            self.budget([action, "-p", "sample", "--bin", "first", "--bin", "other"], f"{action}_cold")
            self.artifacts([("normal", "bin", "first")], native=True)
            self.budget([action, "-p", "sample"], f"{action}_warm")


if __name__ == "__main__":
    unittest.main()
