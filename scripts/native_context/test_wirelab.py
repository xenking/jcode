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

    def test_visibility_requires_the_coordinate_text_and_file(self):
        probe = wirelab.witness_grep
        source = probe.fixture_lines()[96]
        header = "matches: 100 in 1 files\nlease.rs\n"
        observed = f"{header}      - @ 97 {source}"
        self.assertEqual(probe.observed_lines(observed), {97})
        for wrong in (observed.replace("@ 97", "@ 96"),
                      observed.replace("marker_097", "marker_0970"),
                      observed.replace("ownership", "owners"),
                      observed.replace("lease.rs", "unrelated.rs"),
                      observed.replace("lease.rs", "lease.rs\nother.rs"),
                      header + "marker_097 in a generated summary"):
            self.assertEqual(probe.observed_lines(wrong), set())
        self.assertEqual(probe.header("100 in metadata\nnotlease.rs"), (False, False))
        all_lines = header + "\n".join(f"    - @ {i} {line}" for i, line in enumerate(probe.fixture_lines(), 1))
        self.assertTrue(probe.complete_original(all_lines))
        self.assertFalse(probe.complete_original(all_lines.replace("@ 97", "@ 96")))

    def test_neural_misses_are_visible_in_the_summary(self):
        rows = {"C-Q-50": dict(original_sha256="a", goal_visible=False)}
        summary = wirelab.comparisons(rows, ["C-Q"], [50, 97, "absent"])
        self.assertEqual(summary["missed_positions"], {"C-Q": [50]})
        self.assertEqual(summary["issues"], [])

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
