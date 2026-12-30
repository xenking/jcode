import os
from pathlib import Path
import tempfile
import unittest

import wirelab
from matrix import ARMS


class WireLabTests(unittest.TestCase):
    def test_matrix_coverage(self):
        self.assertEqual(len(ARMS), 28)
        self.assertEqual(wirelab.GOALS, (1, 50, 97, 100, "absent"))
        self.assertNotIn(wirelab.goal_marker("absent"), "\n".join(wirelab.witness_grep.fixture_lines()))
        self.assertNotEqual(wirelab.grep("one", 1)[2]["intent"], wirelab.grep("two", 97)[2]["intent"])

    def test_normalization_preserves_wire_payload(self):
        value = {"messages": [
            {"role": "user", "content": "[2026-12-30T19:20:32.123Z] Find marker_097"},
            {"role": "tool", "content": "[tool timing: duration=1ms] actual result"}]}
        normalized = wirelab.normalize(value, Path("/private/runtime"), "session_fixture")
        self.assertEqual(normalized["messages"][0]["content"], "[<timestamp>] Find marker_097")
        self.assertEqual(normalized["messages"][1]["content"], "[tool timing] actual result")

    def test_checkpoint_retries_failure_and_caches_success(self):
        with tempfile.TemporaryDirectory() as directory:
            out = Path(directory)
            policy = os.umask(0o077)
            try:
                def failing():
                    raise ValueError("transient")
                self.assertEqual(wirelab.checkpoint(out, "C-97", {"arm": "C"}, failing), (None, False))
                evidence = {"wire_bytes": 42}
                self.assertEqual(wirelab.checkpoint(out, "C-97", {"arm": "C"}, lambda: evidence),
                                 (evidence, False))
                self.assertEqual(wirelab.checkpoint(out, "C-97", {"arm": "C"}, failing), (evidence, True))
                with self.assertRaisesRegex(ValueError, "identity changed"):
                    wirelab.checkpoint(out, "C-97", {"arm": "A"}, failing)
            finally:
                os.umask(policy)

    def test_comparisons_flag_original_or_off_wire_drift(self):
        rows = {"A-97": dict(original_sha256="a", normalized_wire="x"),
                "A0-97": dict(original_sha256="b", normalized_wire="y")}
        report = wirelab.comparisons(rows, ["A", "A0"], [97])
        self.assertEqual(report["normalized_A_A0"], {"97": False})
        self.assertEqual(len(report["issues"]), 2)


if __name__ == "__main__":
    unittest.main()
