import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


AUDIT = Path(__file__).resolve().with_name("audit_merge_fork.py")


class AuditMergeForkTests(unittest.TestCase):
    def test_reports_fork_addition_dropped_from_upstream_untouched_path(self):
        with tempfile.TemporaryDirectory() as directory:
            repo = Path(directory)
            env = {
                **os.environ,
                "GIT_CONFIG_GLOBAL": os.devnull,
                "GIT_CONFIG_NOSYSTEM": "1",
                "GIT_AUTHOR_NAME": "Audit Fixture",
                "GIT_AUTHOR_EMAIL": "audit@example.invalid",
                "GIT_COMMITTER_NAME": "Audit Fixture",
                "GIT_COMMITTER_EMAIL": "audit@example.invalid",
            }

            def run(*args):
                return subprocess.run(
                    args, cwd=repo, env=env, check=True, capture_output=True, text=True
                ).stdout

            def git(*args):
                return run("git", *args).strip()

            git("init", "-qb", "fork")
            source = repo / "feature.py"
            original = "# Shared file\n"
            addition = "def fork_feature():\n    return 'fork'\n"
            source.write_text(original, encoding="utf-8")
            git("add", "feature.py")
            git("commit", "-qm", "base")
            base = git("rev-parse", "HEAD")
            git("branch", "upstream")

            source.write_text(original + addition, encoding="utf-8")
            git("commit", "-qam", "fork feature")
            fork = git("rev-parse", "HEAD")
            git("checkout", "-q", "upstream")
            (repo / "README").write_text("upstream\n", encoding="utf-8")
            git("add", "README")
            git("commit", "-qm", "unrelated upstream change")
            upstream = git("rev-parse", "HEAD")

            git("checkout", "-q", "fork")
            git("merge", "-q", "--no-commit", "--no-ff", "upstream")
            source.write_text(original, encoding="utf-8")
            git("add", "feature.py")
            git("commit", "-qm", "merge drops fork feature")

            self.assertEqual(git("rev-list", "--parents", "-n1", "HEAD").split()[1:],
                             [fork, upstream])
            self.assertEqual(git("diff", "--name-only", base, upstream, "--", "feature.py"), "")
            output = run(sys.executable, str(AUDIT), "HEAD")
            self.assertIn("feature.py (2 lines):", output)
            self.assertIn("  2: def fork_feature():", output)
            self.assertIn("  3:     return 'fork'", output)


if __name__ == "__main__":
    unittest.main()
