#!/usr/bin/env python3
"""Check a fork release candidate before requesting exact-commit CI."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
CHECKS = [
    ['cargo', 'fmt', '--all', '--', '--check'],
    ['cargo', 'metadata', '--locked', '--format-version', '1'],
    *[[sys.executable, f'scripts/check_{check}.py'] for check in (
        'module_files', 'code_size_budget', 'test_size_budget', 'panic_budget',
        'unsafe_budget', 'swallowed_error_budget', 'wildcard_reexport_budget',
        'dependency_boundaries')],
    [sys.executable, '-m', 'unittest', 'scripts/test_post_discord_release.py'],
]


def preflight():
    def check(cmd):
        try:
            result = subprocess.run(cmd, cwd=ROOT, text=True, capture_output=True, timeout=300)
        except (OSError, subprocess.TimeoutExpired) as exc:
            return str(exc)
        return None if result.returncode == 0 else result.stdout + result.stderr

    failed = []
    with ThreadPoolExecutor(max_workers=4) as pool:
        for cmd, error in zip(CHECKS, pool.map(check, CHECKS)):
            if error is not None:
                failed.append(' '.join(cmd))
                print(f'FAILED: {failed[-1]}\n{error}', file=sys.stderr)
    if failed:
        print('Fix before pushing: ' + ', '.join(failed), file=sys.stderr)
        return 1
    print('Preflight passed. Run manual fork CI for the exact commit before quick-release.')
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('action', choices=['preflight'])
    parser.parse_args()
    return preflight()


if __name__ == '__main__':
    sys.exit(main())
