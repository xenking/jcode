#!/usr/bin/env python3
"""Enforce jcode agent-prose byte budgets and fork-repo invariants."""

import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
LIMITS = {
    "AGENTS.md": 3600,
    "CLAUDE.md": 400,
}


def main() -> int:
    errors: list[str] = []
    for rel, max_bytes in LIMITS.items():
        path = ROOT / rel
        if not path.is_file():
            errors.append(f"missing required instruction file: {rel}")
            continue
        size = path.stat().st_size
        if size > max_bytes:
            errors.append(
                f"{rel} exceeds {max_bytes} bytes ({size}); move mechanically checkable rules into tests/lints"
            )
    if errors:
        for err in errors:
            print(f"FAIL: {err}", file=sys.stderr)
        return 1
    print("OK: jcode agent prose budgets verified")
    return 0


if __name__ == "__main__":
    sys.exit(main())
