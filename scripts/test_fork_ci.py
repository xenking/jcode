#!/usr/bin/env python3
"""Verify the routing guard against the actual fork workflow and regressions."""

import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest

from check_fork_removals import MANUAL_CONDITION, PR_CONDITION, check_fork_ci


WORKFLOW = (Path(__file__).resolve().parents[1] / ".github/workflows/ci.yml").read_text()


class ForkCiTests(unittest.TestCase):
    def test_tracked_workflow(self):
        self.assertEqual(check_fork_ci(WORKFLOW), [])

    def test_remote_release_helper_is_preflight_only(self):
        script = Path(__file__).with_name("remote_release.py")
        for action in ("request-ci", "publish"):
            with self.subTest(action=action):
                result = subprocess.run(
                    ["python3", str(script), action], capture_output=True, text=True
                )
                self.assertEqual(result.returncode, 2)
                self.assertIn("invalid choice", result.stderr)

    def test_rejects_optional_job_running_on_pr_or_push(self):
        workflow = WORKFLOW.replace(f"if: {MANUAL_CONDITION}", "if: true")
        self.assertIn("ci-prune: CI job windows-build-test must run only on fork manual dispatch",
                      check_fork_ci(workflow))

    def test_rejects_an_unconditional_or_disabled_pr_gate(self):
        workflow = WORKFLOW.replace(f"if: {PR_CONDITION}", "if: false")
        self.assertIn("ci-prune: CI job quality must stay off fork pushes and run on PR/manual",
                      check_fork_ci(workflow))

    def test_rejects_macos_target_on_linux_runner(self):
        workflow = WORKFLOW.replace('runs-on: ${{ matrix.os }}', 'runs-on: ubuntu-latest')
        self.assertIn('ci-prune: native CI matrix must run on the matching host OS',
                      check_fork_ci(workflow))

    def test_fork_disables_hosted_routing_without_using_secrets_in_conditions(self):
        self.assertNotRegex(WORKFLOW, r'(?m)^\s+if: .*secrets\.')
        self.assertIn("github.repository != 'xenking/jcode' && secrets.JUSTRUST_API_KEY != ''", WORKFLOW)
        self.assertIn("JUSTRUST_CI_DISABLE: ${{ github.repository == 'xenking/jcode' && '1' || '0' }}",
                      WORKFLOW)
        # Both hosted install sites must stay env-gated. The build job's copy is
        # additionally Linux-scoped because the hosted installer is Linux-only.
        self.assertEqual(WORKFLOW.count("if: ${{ env.JCODE_CI_HAS_JUSTRUST == 'true' }}"), 1)
        self.assertEqual(
            WORKFLOW.count("if: ${{ runner.os == 'Linux' && env.JCODE_CI_HAS_JUSTRUST == 'true' }}"), 1
        )
        self.assertEqual(WORKFLOW.count("run: bash scripts/install_justrust_hosted_ci.sh"), 2)

    def test_ci_cannot_silently_refresh_the_lockfile(self):
        command = re.compile(r'(?:cargo|"\$CARGO_BIN"|"\$\(rustup which cargo\)"|scripts/justrust_ci_run\.sh) '
                             r'(?:build|check|test|clippy)\b')
        execution = [line for line in WORKFLOW.splitlines()
                     if not line.lstrip().startswith('#') and command.search(line)]
        self.assertGreaterEqual(len(execution), 15)
        for line in execution:
            with self.subTest(command=line.strip()):
                self.assertIn('--locked', line)
        self.assertIn('git diff --exit-code -- Cargo.lock', WORKFLOW)

    def test_native_arm64_release_check_is_mandatory_whenever_its_job_runs(self):
        job = WORKFLOW.split('  windows-arm64-check:\n', 1)[1].split('\n  windows-cross-check:', 1)[0]
        self.assertIn(f'if: {MANUAL_CONDITION}', job)
        self.assertIn('runs-on: windows-latest', job)
        self.assertIn('arch: amd64_arm64', job)
        self.assertIn('targets: aarch64-pc-windows-msvc', job)
        self.assertIn('JUSTRUST_TOOLCHAIN: system', job)
        self.assertIn('JUSTRUST_DISABLE: "1"', job)
        self.assertIn('& justrust check --local --locked -p jcode --bins '
                      '--target aarch64-pc-windows-msvc --no-default-features --features pdf', job)
        self.assertIn('if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }', job)
        self.assertNotIn('continue-on-error:', job)
        self.assertNotIn('\n        if:', job)

    def test_quality_gates_report_independent_failures(self):
        quality = WORKFLOW.split('  quality:\n', 1)[1].split('\n  build:', 1)[0]
        steps = re.split(r'^      - name: ', quality, flags=re.MULTILINE)[1:]
        self.assertGreaterEqual(len(steps), 15)
        for step in steps:
            name = step.splitlines()[0]
            with self.subTest(step=name):
                if name not in ('Install hosted justrust client', 'Check module declarations resolve'):
                    self.assertIn('if: ${{ !cancelled()', step)
                self.assertNotRegex(step, r'\bcontinue-on-error:\s*true\b')
        self.assertIn('justrust_ci_run.sh clippy --locked --all-targets --all-features -- -D warnings', quality)
        for script in ('check_code_size_budget.py', 'check_test_size_budget.py',
                       'check_panic_budget.py', 'check_swallowed_error_budget.py'):
            self.assertIn(f'run: python3 scripts/{script}\n', quality)

    def test_compiler_lookup_failure_is_not_masked_by_export(self):
        match = re.search(r'^          (RUSTC=.*)\n          (export RUSTC)\n'
                          r'          (CARGO_BIN=.*)\n', WORKFLOW, re.MULTILINE)
        self.assertIsNotNone(match, 'compiler discovery must be separate from export')
        fragment = '\n'.join(match.groups()) + '\nprintf should-not-run\n'
        with tempfile.TemporaryDirectory() as temp:
            rustup = Path(temp) / 'rustup'
            rustup.write_text('#!/bin/sh\nexit 17\n')
            rustup.chmod(0o755)
            env = {key: value for key, value in os.environ.items()
                   if not key.startswith('BASH_FUNC_') and key != 'BASH_ENV'}
            env['PATH'] = f'{temp}:{os.environ["PATH"]}'
            result = subprocess.run(['/bin/bash', '-eu', '-c', fragment],
                                    env=env, capture_output=True, text=True)
            self.assertEqual(result.returncode, 17, result.stderr)
            self.assertNotIn('should-not-run', result.stdout)

    def test_rejects_an_extra_job(self):
        workflow = WORKFLOW + "\n  expensive-build:\n    runs-on: ubuntu-latest\n"
        self.assertIn("ci-prune: CI job set changed; reconcile the fork routing policy",
                      check_fork_ci(workflow))


if __name__ == "__main__":
    unittest.main()
