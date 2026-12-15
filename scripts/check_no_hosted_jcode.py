#!/usr/bin/env python3
"""This fork never contacts a jcode.sh host and never sends telemetry.

The upstream repository keeps re-introducing both: hosted defaults such as
`https://api.jcode.sh/v1`, pricing/account links, and a telemetry sender. This
gate fails the build when any of them comes back, so an upstream merge has to
make a deliberate decision instead of silently restoring the hosted service.

Scope: tracked source, scripts and manifests. Markdown docs, the vendored
`ratatui` tree and the separate `telemetry-worker` server deployment are out of
scope. Fragments are assembled at runtime so the gate never trips on itself.
"""
from __future__ import annotations

import argparse
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]

SELF = {
    "scripts/check_no_hosted_jcode.py",
    "scripts/test_check_no_hosted_jcode.py",
}
EXCLUDED_PREFIXES = ("vendor/", "telemetry-worker/", "changelog/", "docs/")
SCANNED_SUFFIXES = {
    ".rs",
    ".sh",
    ".bash",
    ".ps1",
    ".py",
    ".toml",
    ".json",
    ".yml",
    ".yaml",
    ".nix",
    ".desktop",
}

DOMAIN = "jcode" + ".sh"
HOST_PATTERN_TEXT = DOMAIN
TELEMETRY_SENDERS = tuple(
    sender
    for sender in (
        "telemetry." + DOMAIN,
        "posthog" + ".com",
        "sentry" + ".io",
        "amplitude" + ".com",
        "api.segment" + ".io",
        "mixpanel" + ".com",
    )
)

TELEMETRY_CRATE = "crates/jcode-telemetry-core/src/lib.rs"
TELEMETRY_NETWORK_TOKENS = (
    "req" + "west::",
    "hyper::",
    "std::net",
    "TcpStream",
    "TcpListener",
    "https://",
    "http://",
)


def tracked_files(root: Path = ROOT) -> list[Path]:
    listing = subprocess.run(
        ["git", "-C", str(root), "ls-files", "-z"],
        capture_output=True,
        check=False,
    )
    if listing.returncode != 0:
        return []
    names = [n for n in listing.stdout.decode("utf-8", "replace").split("\0") if n]
    return [root / name for name in sorted(names)]


def scanned(path: Path, root: Path = ROOT) -> bool:
    relative = path.relative_to(root).as_posix()
    if relative in SELF or relative.startswith(EXCLUDED_PREFIXES):
        return False
    return path.suffix in SCANNED_SUFFIXES


def violations(root: Path = ROOT) -> list[str]:
    errors: list[str] = []
    for path in tracked_files(root):
        if not scanned(path, root) or not path.is_file() or path.is_symlink():
            continue
        relative = path.relative_to(root).as_posix()
        try:
            text = path.read_text(encoding="utf-8", errors="replace")
        except OSError as error:
            errors.append(f"{relative}: cannot read ({error})")
            continue
        for lineno, line in enumerate(text.splitlines(), start=1):
            lowered = line.lower()
            if HOST_PATTERN_TEXT in lowered:
                errors.append(
                    f"{relative}:{lineno}: names a jcode.sh host; this fork has no hosted default"
                )
                continue
            for sender in TELEMETRY_SENDERS:
                if sender in lowered:
                    errors.append(
                        f"{relative}:{lineno}: telemetry sender {sender}; this fork sends none"
                    )

    facade = root / TELEMETRY_CRATE
    if facade.exists():
        text = facade.read_text(encoding="utf-8", errors="replace")
        for token in TELEMETRY_NETWORK_TOKENS:
            if token in text:
                errors.append(
                    f"{TELEMETRY_CRATE}: no-op telemetry facade gained network access ({token})"
                )
    return errors


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--test", action="store_true", help="also run the guard regression tests")
    args = parser.parse_args()
    errors = violations()
    if errors:
        for error in errors:
            print(error, file=sys.stderr)
        print(f"{len(errors)} hosted/telemetry violation(s)", file=sys.stderr)
        return 1
    print("no hosted jcode.sh host and no telemetry sender")
    if args.test:
        suite = ROOT / "scripts/test_check_no_hosted_jcode.py"
        return subprocess.call([sys.executable, str(suite)])
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
