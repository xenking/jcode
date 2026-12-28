#!/usr/bin/env python3
"""Real pushes through the real hook into a local bare repository."""

import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parent.parent
URL = "git@github.com:xenking/jcode.git"


class PushReceiptTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.temp = Path(temp.name)
        self.home = self.temp / "home"
        self.repo = self.temp / "repo"
        self.env = {k: v for k, v in os.environ.items() if not k.startswith(("GIT_", "JCODE_"))}
        self.env |= {
            "JCODE_HOME": str(self.home),
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_CONFIG_SYSTEM": os.devnull,
        }
        bare = self.temp / "remote.git"
        subprocess.run(["git", "init", "-q", "--bare", bare], check=True, env=self.env)
        subprocess.run(["git", "init", "-q", "-b", "master", self.repo], check=True, env=self.env)
        self.git("config", "user.name", "t")
        self.git("config", "user.email", "t@t")
        self.remote("origin", URL, bare)
        self.commit("src/a.rs", "base")
        self.git("push", "-q", "origin", "master")
        hooks = self.temp / "hooks"
        hooks.mkdir()
        # The tracked hook, pointed at this checkout's script.
        hook = (ROOT / ".githooks/pre-push").read_text().replace("$root", str(ROOT))
        (hooks / "pre-push").write_text(hook)
        (hooks / "pre-push").chmod(0o755)
        self.git("config", "core.hooksPath", str(hooks))

    def git(self, *args, **env):
        return subprocess.run(
            ["git", "-C", self.repo, *args], check=True, text=True, capture_output=True,
            env=self.env | env,
        ).stdout.strip()

    def remote(self, name, url, bare):
        """git-receive-pack runs locally while the hook still sees the GitHub URL."""
        self.git("remote", "add", name, url)
        ssh = self.temp / f"ssh-{name}"
        ssh.write_text(f"#!/bin/sh\nexec git receive-pack '{bare}'\n")
        ssh.chmod(0o755)
        self.env["GIT_SSH"] = str(ssh)

    def commit(self, path, text):
        target = self.repo / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(text)
        self.git("add", "-A")
        self.git("commit", "-q", "-m", path)
        return self.git("rev-parse", "HEAD")

    def push(self, *args, **env):
        done = subprocess.run(
            ["git", "-C", self.repo, "push", *args], text=True, capture_output=True,
            env=self.env | env,
        )
        self.stderr = done.stderr
        return done.returncode == 0

    def write(self, path, value):
        path = self.home / path
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(value))

    def smoke(self, sha, result="PASS"):
        self.write(f"rollout-acceptance/{sha}.json",
                   {"result": result, "pair": {"cli": sha, "desktop": "f" * 40}})

    def test_runtime_code_needs_a_receipt_only_on_the_primary_branch(self):
        self.commit("src/a.rs", "new")
        self.assertFalse(self.push("origin", "HEAD:master"))
        self.assertIn("src/a.rs", self.stderr)
        self.assertTrue(self.push("origin", "HEAD:feature"), self.stderr)

    def test_every_spelling_of_the_destination_is_seen(self):
        self.commit("src/a.rs", "new")
        self.git("config", "push.default", "current")
        for args in ([], ["origin"], ["origin", "master"], ["origin", "HEAD:refs/heads/master"],
                     ["--all", "origin"], [URL, "HEAD:master"]):
            with self.subTest(args=args):
                self.assertFalse(self.push(*args))
                self.assertIn("Push receipt", self.stderr)

    def test_smoke_receipt_covers_its_commit_and_not_later_code(self):
        sha = self.commit("src/a.rs", "new")
        self.smoke(sha, "FAIL")
        self.assertFalse(self.push("origin", "HEAD:master"))
        self.smoke(sha)
        self.commit("README.md", "docs after the smoke")
        self.assertTrue(self.push("origin", "HEAD:master"), self.stderr)
        self.commit("src/a.rs", "newer")
        self.assertFalse(self.push("origin", "HEAD:master"))

    def test_verify_runs_count_once_cleaned_and_passed(self):
        sha = self.commit("src/a.rs", "new")
        self.write("verification-evidence/cli/run.json", {"repo_head": sha, "cleaned": False})
        self.write("verification-evidence/cli/drive-001.json", {"status": "passed"})
        self.assertFalse(self.push("origin", "HEAD:master"))
        self.write("scratch/desk/run.json", {"phase": "cleaned", "sources": {"/gone": {"head": sha}}})
        self.write("scratch/desk/x-proof.json", {"passed": False})
        self.assertFalse(self.push("origin", "HEAD:master"))
        self.write("scratch/desk/x-proof.json", {"passed": True})
        self.assertTrue(self.push("origin", "HEAD:master"), self.stderr)

    def test_files_outside_the_binary_need_no_receipt(self):
        for path in ("docs/x.txt", "scripts/tool.py", "crates/a/src/b_tests.rs",
                     "crates/a/tests/c.rs", ".github/workflows/ci.yml"):
            self.commit(path, "x")
        self.assertTrue(self.push("origin", "HEAD:master"), self.stderr)

    def test_a_script_embedded_in_the_binary_is_runtime_code(self):
        self.smoke(self.commit("src/a.rs", 'include_str!("../scripts/tool.py")'))
        self.assertTrue(self.push("origin", "HEAD:master"), self.stderr)
        self.commit("scripts/tool.py", "x")
        self.assertFalse(self.push("origin", "HEAD:master"))

    def test_sync_owner_and_other_repositories_pass(self):
        self.commit("src/a.rs", "new")
        self.assertTrue(self.push("--dry-run", "origin", "HEAD:master",
                                  JCODE_PUSH_CHECKED_BY="xk-upstream-sync"), self.stderr)
        self.git("remote", "set-url", "origin", "git@github.com:someone/jcode.git")
        self.assertTrue(self.push("--dry-run", "origin", "HEAD:master"), self.stderr)
        self.git("remote", "set-url", "origin", URL)
        self.assertFalse(self.push("--dry-run", "origin", "HEAD:master"))
        self.write("push-verify-skip", {})
        self.assertTrue(self.push("origin", "HEAD:master"), self.stderr)


if __name__ == "__main__":
    unittest.main()
