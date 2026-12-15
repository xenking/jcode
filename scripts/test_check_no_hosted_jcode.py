#!/usr/bin/env python3
"""Guard self-test for check_no_hosted_jcode.py."""
from pathlib import Path
import subprocess
import tempfile
import unittest

import check_no_hosted_jcode as gate

DOMAIN = "jcode" + ".sh"


class NoHostedTests(unittest.TestCase):
    def check(self, files):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for name, body in files.items():
                path = root / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(body)
            subprocess.run(["git", "-C", directory, "init", "-q"], check=True)
            subprocess.run(["git", "-C", directory, "add", "-A"], check=True)
            return gate.violations(root)

    def test_hosted_default_in_rust_is_rejected(self):
        errors = self.check({"src/lib.rs": f'const BASE: &str = "https://api.{DOMAIN}/v1";\n'})
        self.assertEqual(len(errors), 1)
        self.assertIn("src/lib.rs:1:", errors[0])

    def test_hosted_link_in_script_manifest_is_rejected(self):
        self.assertEqual(len(self.check({"run.sh": f"curl https://{DOMAIN}/install\n"})), 1)
        self.assertEqual(len(self.check({"pkg/Cargo.toml": f'homepage = "https://{DOMAIN}"\n'})), 1)

    def test_hosted_dashboard_shortcut_is_rejected(self):
        errors = self.check({"dashboard.desktop": f"Exec=dashboard --gateway https://runtime.{DOMAIN}\n"})
        self.assertEqual(len(errors), 1)
        self.assertIn("dashboard.desktop:1:", errors[0])

    def test_telemetry_sender_is_rejected(self):
        self.assertEqual(
            len(self.check({"src/a.rs": 'const T: &str = "https://telemetry.' + DOMAIN + '";\n'})),
            1,
        )

    def test_telemetry_facade_must_stay_offline(self):
        errors = self.check(
            {gate.TELEMETRY_CRATE: "pub fn x() { let _ = reqwest::get(\"http://x\"); }\n"}
        )
        self.assertTrue(any("network access" in error for error in errors))

    def test_docs_and_worker_deployment_are_out_of_scope(self):
        self.assertEqual(self.check({"docs/guide.md": f"see https://{DOMAIN}\n"}), [])

    def test_markdown_and_clean_sources_pass(self):
        self.assertEqual(
            self.check({"src/lib.rs": 'pub const X: &str = "https://gateway.example/v1";\n'}),
            [],
        )


if __name__ == "__main__":
    unittest.main()
