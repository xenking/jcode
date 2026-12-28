"""Regression tests for the committed-tree Cargo guard and upstream merges."""

from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
import tomllib
import unittest

from check_fork_removals import MERMAID_FORK, MERMAID_MANIFEST, inspect


HELPER = Path(__file__).with_name("keep_fork_cargo_sources.py")
R1 = "1" * 40
R2 = "2" * 40
NAME = "agentgrep"
MANIFEST = "crates/jcode-app-core/Cargo.toml"
LOCK = "Cargo.lock"
FORM = 'form-mermaid = { path = "../../vendor/form-mermaid", optional = true }'
FALLBACK = (f'mermaid-rs-renderer = {{ git = "{MERMAID_FORK}", rev = "{R1}", '
            'optional = true, default-features = false }')
FALLBACK_LOCK = f'''version = 4
[[package]]
name = "mermaid-rs-renderer"
source = "git+{MERMAID_FORK}?rev={R1}#{R1}"
'''


class GitFixture(unittest.TestCase):
    def setUp(self):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.git("init", "-q", "-b", "fork")
        self.git("config", "user.name", "Cargo source fixture")
        self.git("config", "user.email", "fixture@example.invalid")
        self.git("config", "commit.gpgsign", "false")
        self.git("config", "core.hooksPath", "/dev/null")
        # Also support running the fixture through the shell test's file-only Git.
        self.git("config", "core.autocrlf", "false")

    def git(self, *args, check=True):
        return subprocess.run(["git", "-C", self.root, *args], check=check,
                              text=True, capture_output=True)

    def write(self, path, data):
        file = self.root / path
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text(data, encoding="utf-8")

    def commit(self):
        self.git("add", "-A")
        self.git("commit", "-qm", "fixture")

    def set_pin(self, owner, key, value, commit, features="svg", version="0.3.1"):
        url = f"https://github.com/{owner}/{NAME}.git"
        self.write(MANIFEST, f'''[dependencies]
{NAME} = {{ git = "{url}", {key} = "{value}", features = ["{features}"], default-features = false }}
''')
        self.write(LOCK, f'''version = 4

[[package]]
name = "{NAME}"
version = "{version}"
source = "git+{url}?{key}={value}#{commit}"
''')

    def fork(self, incoming):
        self.set_pin("1jehuang", "tag", "v0.3.1", R1)
        self.commit()
        self.git("switch", "-qc", "incoming")
        incoming()
        self.commit()
        self.git("switch", "-q", "fork")
        self.set_pin("xenking", "rev", R1, R1)
        self.commit()

    def helper(self, *args):
        return subprocess.run([sys.executable, HELPER, "jcode", self.root, *args],
                              text=True, capture_output=True)

    def test_conflict_keeps_fork_source_and_upstream_non_pin_changes(self):
        self.fork(lambda: self.set_pin("1jehuang", "tag", "v0.3.1", R1, "scene", "0.3.1+svg"))
        self.assertEqual(self.helper("incoming").returncode, 0)
        merge = self.git("merge", "--no-ff", "--no-commit", "incoming", check=False)
        self.assertEqual(merge.returncode, 1, merge.stderr)
        self.assertIn(MANIFEST, merge.stdout)
        self.assertIn(LOCK, merge.stdout)
        result = self.helper("MERGE_HEAD", "--resolve")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.git("diff", "--name-only", "--diff-filter=U").stdout, "")
        dep = tomllib.loads((self.root / MANIFEST).read_text())["dependencies"][NAME]
        self.assertEqual(dep["features"], ["scene"])
        self.assertEqual(dep["rev"], R1)
        self.assertEqual(dep["git"], f"https://github.com/xenking/{NAME}.git")
        package = tomllib.loads((self.root / LOCK).read_text())["package"][0]
        self.assertEqual(package["version"], "0.3.1+svg")
        self.assertEqual(package["source"], f"git+{dep['git']}?rev={R1}#{R1}")

    def test_upstream_pin_bump_refused_until_fork_pin_matches(self):
        self.fork(lambda: self.set_pin("1jehuang", "rev", R2, R2))
        result = self.helper("incoming")
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"{MANIFEST}: upstream changed {NAME} to rev={R2}", result.stderr)
        self.assertIn("pin that revision on the fork before merging", result.stderr)
        self.assertEqual(self.git("status", "--porcelain").stdout, "")
        self.set_pin("xenking", "rev", R2, R2)
        self.commit()
        self.assertEqual(self.helper("incoming").returncode, 0)

    def test_retargeted_tag_names_new_commit(self):
        self.fork(lambda: self.set_pin("1jehuang", "tag", "v0.3.1", R2))
        result = self.helper("incoming")
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"tag=v0.3.1 ({R2})", result.stderr)

    def test_guard_checks_nested_committed_cargo_files_in_both_repos(self):
        self.write("Cargo.toml", '''[package]
name = "fixture"
repository = "https://github.com/1jehuang/jcode"
[dependencies]
good = { git = "https://github.com/xenking/good", rev = "abc" }
# git = "https://github.com/1jehuang/comment"
''')
        self.write("vendor/fixture/Cargo.toml", '''[target.'cfg(unix)'.dependencies.bad]
git = "ssh://git@GitHub.com/1JeHuang/bad.git"
rev = "bad"
[patch."https://github.com/1jehuang/patched"]
patched = { path = "../patched" }
''')
        self.write("vendor/fixture/Cargo.lock", '''[[package]]
name = "bad"
source = "git+https://github.com/1jehuang/bad.git?rev=bad#bad"
dependencies = ["other 1.0.0 (git+https://github.com/1jehuang/other?rev=bad#bad)"]
''')
        for path in (MERMAID_MANIFEST, "crates/jcode-desktop-harness/Cargo.toml", "crates/jcode-desktop-ui/Cargo.toml"):
            self.write(path, "[dependencies]\n")
        self.commit()
        self.write("vendor/fixture/Cargo.toml", "[dependencies]\n")
        for repo in ("jcode", "desktop"):
            with self.subTest(repo=repo):
                problems = [p for p in inspect(self.root, repo, "HEAD", []) if p.startswith("fork-cargo-sources:")]
                self.assertEqual(len(problems), 4)
                self.assertTrue(any("vendor/fixture/Cargo.toml still names" in p for p in problems))
                self.assertTrue(any("vendor/fixture/Cargo.toml still names https://github.com/1jehuang/patched" in p for p in problems))
                self.assertTrue(any("vendor/fixture/Cargo.lock still names https://github.com/1jehuang/other" in p for p in problems))

    def mermaid_problems(self, form=FORM, fallback=FALLBACK, vendored=True,
                         lock=FALLBACK_LOCK, features='"dep:form-mermaid", "dep:mermaid-rs-renderer"'):
        self.write(MERMAID_MANIFEST, f"[features]\nrenderer = [{features}]\n[dependencies]\n{form}\n{fallback}\n")
        self.write(LOCK, lock)
        vendor = self.root / "vendor/form-mermaid/Cargo.toml"
        if vendored:
            self.write("vendor/form-mermaid/Cargo.toml", '[package]\nname = "form-mermaid"\n')
        else:
            vendor.unlink(missing_ok=True)
        self.commit()
        return [p for p in inspect(self.root, "jcode", "HEAD", []) if p.startswith("mermaid-form-owner:")]

    def test_mermaid_prefers_vendored_form_and_keeps_the_pinned_fallback(self):
        self.assertEqual(self.mermaid_problems(), [])
        self.assertEqual(self.mermaid_problems(form='form-mermaid = "0.1"'),
                         [f"mermaid-form-owner: {MERMAID_MANIFEST} must prefer vendor/form-mermaid for accepted flowcharts"])
        self.assertEqual(self.mermaid_problems(vendored=False),
                         ["mermaid-form-owner: vendor/form-mermaid is missing"])
        for fallback in ("", FALLBACK.replace("xenking", "1jehuang"), FALLBACK.replace(R1, "main")):
            self.assertEqual(self.mermaid_problems(fallback=fallback),
                             [f"mermaid-form-owner: {MERMAID_MANIFEST} must pin the SVG-only fork renderer for diagrams Form refuses"])
        self.assertEqual(self.mermaid_problems(features='"dep:form-mermaid"'),
                         [f"mermaid-form-owner: {MERMAID_MANIFEST} must enable both engines in the renderer feature"])
        self.assertEqual(self.mermaid_problems(lock=FALLBACK_LOCK.replace(R1, R2)),
                         ["mermaid-form-owner: Cargo.lock must use only the pinned fork renderer for fallback"])

    def test_form_in_upstream_does_not_replace_the_fork_fallback_pin(self):
        def write_manifest(fallback):
            self.write(MERMAID_MANIFEST, f"[dependencies]\n{FORM}\n{fallback}\n")

        write_manifest("")
        self.commit()
        self.git("switch", "-qc", "incoming")
        self.write("unrelated", "upstream change")
        self.commit()
        self.git("switch", "-q", "fork")
        write_manifest(FALLBACK)
        self.write(LOCK, FALLBACK_LOCK)
        self.commit()
        result = self.helper("incoming")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.git("merge", "--no-ff", "incoming")
        self.assertEqual(tomllib.loads((self.root / MERMAID_MANIFEST).read_text())
                         ["dependencies"]["mermaid-rs-renderer"]["rev"], R1)


if __name__ == "__main__":
    unittest.main()
