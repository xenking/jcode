#!/usr/bin/env python3
import tempfile
import unittest
from pathlib import Path

import check_worktree_targets as c


def make_target(path: Path, size: int = 0):
    (path / "debug/.fingerprint").mkdir(parents=True)
    (path / "CACHEDIR.TAG").write_bytes(c.CACHEDIR_SIGNATURE + b"\n")
    if size:
        (path / "blob").write_bytes(b"x" * size)


class WorktreeTargetTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(tempfile.mkdtemp())

    def test_targets_are_found_by_content_whatever_the_directory_is_called(self):
        make_target(self.root / "wt-a" / "machete-target")
        (self.root / "wt-a" / "target-not-cargo").mkdir()
        cargo, node = c.find_build_dirs(self.root / "wt-a")
        self.assertEqual([p.name for p in cargo], ["machete-target"])
        self.assertEqual(node, [])

    def test_a_worktree_dir_that_is_itself_a_target_is_found(self):
        make_target(self.root / "incident-ws-retry-target")
        cargo, _ = c.find_build_dirs(self.root / "incident-ws-retry-target")
        self.assertEqual(len(cargo), 1)

    def test_other_tools_cache_dir_tags_are_not_cargo_targets(self):
        pytest = self.root / "wt-d" / ".pytest_cache"
        pytest.mkdir(parents=True)
        (pytest / "CACHEDIR.TAG").write_bytes(c.CACHEDIR_SIGNATURE + b"\n")
        self.assertEqual(c.find_build_dirs(self.root / "wt-d"), ([], []))

    def test_node_output_is_reported(self):
        (self.root / "wt-b" / "node_modules").mkdir(parents=True)
        cargo, node = c.find_build_dirs(self.root / "wt-b")
        self.assertEqual((cargo, [p.name for p in node]), ([], ["node_modules"]))

    def test_a_worktree_without_the_root_config_is_not_on_the_shared_target(self):
        wt = self.root / "wt-c"
        wt.mkdir()
        self.assertFalse(c.uses_shared_target(wt))
        self.assertTrue(c.ensure_config(self.root))
        self.assertEqual(c.configured_target(wt), c.SHARED_TARGET)
        self.assertTrue(c.uses_shared_target(wt))
        self.assertFalse(c.ensure_config(self.root), "an existing config is left alone")

    def test_a_private_target_over_the_cap_is_a_problem_but_the_shared_one_is_not(self):
        rows = [{"cargo": [(self.root / "p", 3.0), (c.SHARED_TARGET, 30.0)]}]
        problems = c.private_targets(rows, 2.0)
        self.assertEqual(len(problems), 1)
        self.assertIn("private cargo target 3.0 GB", problems[0])


if __name__ == "__main__":
    unittest.main()
