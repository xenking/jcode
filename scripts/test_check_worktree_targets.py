#!/usr/bin/env python3
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import check_worktree_targets as c


def make_target(path: Path, size: int = 0):
    (path / "debug/.fingerprint").mkdir(parents=True)
    (path / "CACHEDIR.TAG").write_bytes(c.CACHEDIR_SIGNATURE + b"\n")
    if size:
        (path / "blob").write_bytes(b"x" * size)


class WorktreeTargetTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)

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

    def test_check_rejects_legacy_config_without_rewriting_it(self):
        wt = self.root / "wt-c"
        make_target(wt / "target")
        config = self.root / ".cargo/config.toml"
        config.parent.mkdir()
        with patch.object(c, "SHARED_TARGET", self.root / "shared-build/target"):
            self.assertEqual(c.main(["--check", str(self.root)]), 0)
            text = f'[build]\ntarget-dir = "{c.SHARED_TARGET}"\n'
            config.write_text(text)
            self.assertEqual(c.main(["--check", str(self.root)]), 1)
            self.assertEqual(config.read_text(), text)
            config.write_text('[build]\njobs = 4\n')
            self.assertEqual(c.main(["--check", str(self.root)]), 0)


if __name__ == "__main__":
    unittest.main()
