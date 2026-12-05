#!/usr/bin/env python3
"""Exercise the tracked text gate against a disposable Git index."""

import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


SCRIPTS = Path(__file__).resolve().parent


class EnglishOnlyTest(unittest.TestCase):
    def test_tracked_changes_and_exact_exceptions(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            scripts = root / "scripts"
            scripts.mkdir()
            blocked = "forbidden" + "sample"
            compound = "second-example"
            dictionary = (hashlib.sha256(term.encode()).hexdigest()
                          for term in (blocked, compound))
            (scripts / "english_only_words.txt").write_text(
                "\n".join(dictionary) + "\n", encoding="utf-8",
            )
            allowlist = scripts / "english_only_allow.json"
            allowlist.write_text("[]", encoding="utf-8")
            tracked = root / "tracked.txt"
            tracked.write_text("Ordinary text.\n", encoding="utf-8")
            subprocess.run(["git", "init", "-q"], cwd=root, check=True)
            subprocess.run(["git", "add", "tracked.txt"], cwd=root, check=True)

            def check():
                return subprocess.run(
                    [sys.executable, SCRIPTS / "check_english_only.py", "--root", root],
                    capture_output=True, text=True, check=False,
                )

            cyrillic = "\u041f\u0440\u0438\u043c\u0435\u0440"
            (root / "untracked.txt").write_text(cyrillic, encoding="utf-8")
            tracked.write_text(f"Not a whole word: {blocked}extra.\n", encoding="utf-8")
            self.assertEqual(check().returncode, 0)

            tracked.write_text(
                f"English text.\n{cyrillic}\nfirst_{blocked.upper()}!\n{compound}\n",
                encoding="utf-8",
            )
            result = check()
            self.assertEqual(result.returncode, 1)
            self.assertIn("tracked.txt:2: Cyrillic", result.stdout)
            self.assertIn("tracked.txt:3: profanity", result.stdout)
            self.assertNotIn(cyrillic, result.stdout)
            self.assertIn("tracked.txt:4: profanity", result.stdout)
            self.assertNotIn(blocked.upper(), result.stdout)

            owner = "xen" + "king"
            for private_path in (f"/Users/{owner}", f"/Users/{owner}/project", f"/home/{owner}"):
                with self.subTest(location=private_path.split("/")[1]):
                    tracked.write_text(json.dumps({"working_dir": private_path}), encoding="utf-8")
                    result = check()
                    self.assertEqual(result.returncode, 1)
                    self.assertIn("tracked.txt:1: private home path", result.stdout)
                    self.assertNotIn(private_path, result.stdout)
            tracked.write_text(f"/Users/{owner}-other/project\n", encoding="utf-8")
            self.assertEqual(check().returncode, 0)

            allowlist.write_text(json.dumps([{
                "path": "tracked.txt",
                "sha256": hashlib.sha256(cyrillic.encode()).hexdigest(),
                "count": 1,
                "reason": "Required script-specific sample.",
            }]), encoding="utf-8")
            tracked.write_text(cyrillic + "\n", encoding="utf-8")
            self.assertEqual(check().returncode, 0)
            tracked.write_text((cyrillic + "\n") * 2, encoding="utf-8")
            self.assertEqual(check().returncode, 1)
            tracked.write_text("Ordinary text.\n", encoding="utf-8")
            self.assertIn("unused exception", check().stdout)


if __name__ == "__main__":
    unittest.main()
