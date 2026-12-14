import importlib.util
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


SCRIPT = Path(__file__).with_name("xk-fork-checks.py")
spec = importlib.util.spec_from_file_location("fork_checks", SCRIPT)
checks = importlib.util.module_from_spec(spec)
spec.loader.exec_module(checks)


class ForkGuardTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        (self.root / "docs").mkdir()
        (self.root / "scripts").mkdir()

    def ledger(self, rows):
        (self.root / "docs" / "FORK_LEDGER.md").write_text(
            checks.HEADER + "\n" + checks.SEPARATOR + "\n" + "\n".join(rows) + "\n"
        )

    def row(self, key, guard, kind="own"):
        return f"| {key} | Keep behavior | {kind} | src | {guard} | `abcdef0` |"

    def invoke(self, *args):
        return subprocess.run(
            [sys.executable, str(SCRIPT), "--repo", str(self.root), *args],
            capture_output=True,
            text=True,
        )

    def test_missing_guard_and_invalid_kind_refuse_the_table(self):
        self.ledger([self.row("feature", "")])
        self.assertIn("including guard", self.invoke("--check").stderr)
        self.ledger([self.row("feature", "`bash scripts/test.sh`", "carried upstream PR")])
        self.assertIn("invalid kind", self.invoke("--check").stderr)

    def test_unknown_guard_script_refuses_structure(self):
        self.ledger([self.row("feature", "`bash scripts/not-there.sh`")])
        result = self.invoke("--check")
        self.assertEqual(result.returncode, 2)
        self.assertIn("guard script does not exist", result.stderr)

    def test_runs_every_guard_and_reports_failure(self):
        (self.root / "scripts" / "red.sh").write_text("exit 9\n")
        (self.root / "scripts" / "green.sh").write_text("touch observed\n")
        self.ledger([
            self.row("first", "`bash scripts/red.sh`"),
            self.row("second", "`bash scripts/green.sh`", "carried upstream PR #6"),
        ])
        self.assertEqual(self.invoke("--check").returncode, 0)
        result = self.invoke()
        self.assertEqual(result.returncode, 1)
        self.assertIn("Failed fork guards: first", result.stderr)
        self.assertTrue((self.root / "observed").exists())
        self.assertEqual(self.invoke("--feature", "second").returncode, 0)

    def test_every_bad_row_is_reported_in_one_pass(self):
        (self.root / "scripts" / "accept.py").write_text("")
        self.ledger([
            self.row("prose", "`bash scripts/accept.py` with a fixture"),
            self.row("placeholder", "`python3 scripts/accept.py --run <evidence-dir>`"),
            "| pending | Keep behavior | own | src | `bash scripts/accept.py` | Introduced with this row |",
        ])
        result = self.invoke("--check")
        self.assertEqual(result.returncode, 2)
        self.assertIn("line 3: guard must be one command", result.stderr)
        self.assertIn("line 4: guard has a placeholder argument", result.stderr)
        self.assertIn("line 5: expected one or more Git commit IDs", result.stderr)
        self.ledger([self.row("bare", "`scripts/accept.py`"), self.row("gone", "`bash scripts/gone.sh`")])
        result = self.invoke("--check")
        self.assertIn("bare: expected justrust, bash or python3 guard", result.stderr)
        self.assertIn("gone: guard script does not exist", result.stderr)

    def test_unittest_module_and_sibling_cli_scripts_are_runnable_guards(self):
        parent = tempfile.TemporaryDirectory()
        self.addCleanup(parent.cleanup)
        self.root = Path(parent.name) / "jcode-desktop"
        (self.root / "docs").mkdir(parents=True)
        sibling = Path(parent.name) / "jcode" / "scripts"
        sibling.mkdir(parents=True)
        (sibling / "shared.py").write_text("")
        self.ledger([
            self.row("suite", "`python3 -m unittest discover -s tests`"),
            self.row("shared", "`python3 ../jcode/scripts/shared.py desktop . HEAD`"),
        ])
        self.assertEqual(self.invoke("--check").returncode, 0)
        self.ledger([self.row("escape", "`python3 ../jcode/other/shared.py`")])
        self.assertIn("guard script does not exist", self.invoke("--check").stderr)

    def test_a_zero_test_cargo_success_is_not_a_guard(self):
        self.assertIsNone(checks.PASSED.search("test result: ok. 0 passed; 0 failed"))
        self.assertIsNotNone(checks.PASSED.search("test result: ok. 1 passed; 0 failed"))
        self.assertIsNotNone(checks.PASSED.search("  tests   2 passed, 0 failed"))


if __name__ == "__main__":
    unittest.main()
