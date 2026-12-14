#!/usr/bin/env python3
"""Validate and run the per-feature guard table from this fork's ledger."""

import argparse
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys
import tempfile


HEADER = "| ID | Change | Kind | Paths | Guard | Commits |"
SEPARATOR = "| --- | --- | --- | --- | --- | --- |"
SPLIT = re.compile(r"(?<!\\)\|")
KIND = re.compile(r"own|carried upstream PR #[1-9][0-9]*")
IDENTIFIER = re.compile(r"[a-z][a-z0-9-]*")
SHA = re.compile(r"`[0-9a-f]{7,40}`(?:, `[0-9a-f]{7,40}`)*")
PLACEHOLDER = re.compile(r"<[^<>]*>")
PASSED = re.compile(r"(?:test result: ok\.\s*|^\s*tests\s+)([1-9][0-9]*) passed", re.MULTILINE)


def parse(text):
    lines = text.splitlines()
    if lines.count(HEADER) != 1:
        raise ValueError("expected one fork guard table")
    start = lines.index(HEADER) + 1
    if start == len(lines) or lines[start] != SEPARATOR:
        raise ValueError("unexpected fork guard table separator")
    entries = {}
    errors = []
    for lineno, line in enumerate(lines[start + 1 :], start + 2):
        if not line.startswith("|"):
            break
        try:
            key, command = parse_row(lineno, line, entries)
        except ValueError as exc:
            errors.append(str(exc))
            continue
        entries[key] = command
    # Report every bad row at once so one sync round can fix the whole table.
    if errors:
        raise ValueError("\n".join(errors))
    if not entries:
        raise ValueError("empty fork guard table")
    return entries


def parse_row(lineno, line, entries):
    cells = [cell.strip() for cell in SPLIT.split(line)[1:-1]]
    if len(cells) != 6 or any(not cell for cell in cells):
        raise ValueError(f"line {lineno}: expected all six cells including guard")
    key, _feature, kind, _paths, guard, commits = cells
    if not IDENTIFIER.fullmatch(key) or key in entries or not KIND.fullmatch(kind):
        raise ValueError(f"line {lineno}: invalid feature ID, duplicate ID, or invalid kind")
    if not SHA.fullmatch(commits):
        raise ValueError(f"line {lineno}: expected one or more Git commit IDs")
    if not (guard.startswith("`") and guard.endswith("`") and guard.count("`") == 2):
        raise ValueError(f"line {lineno}: guard must be one command")
    command = shlex.split(guard[1:-1])
    if any(PLACEHOLDER.search(arg) for arg in command):
        raise ValueError(f"line {lineno}: guard has a placeholder argument")
    return key, command


def validate_guard(root, key, command):
    if not command:
        raise ValueError(f"{key}: missing command")
    if command[0] == "justrust":
        if len(command) < 6 or command[1:3] != ["test", "-p"]:
            raise ValueError(f"{key}: Rust guard must name a package and test filter")
        package = command[3]
        if not IDENTIFIER.fullmatch(package):
            raise ValueError(f"{key}: invalid Cargo package {package!r}")
        manifest = root / "Cargo.toml" if package in {"jcode", "jcode-desktop"} else root / "crates" / package / "Cargo.toml"
        if not manifest.is_file() or not re.search(rf'^name\s*=\s*"{package}"\s*$', manifest.read_text(), re.MULTILINE):
            raise ValueError(f"{key}: Cargo package does not exist: {package}")
        test_filter = command[-1]
        if not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_:]*", test_filter):
            raise ValueError(f"{key}: invalid Rust test filter: {test_filter}")
        source = manifest.parent / "src"
        targets = [source, manifest.parent / "tests"]
        target_name = test_filter.rstrip(":").split("::")[-1]
        if not any(target_name in path.read_text(errors="replace") for target in targets for path in target.rglob("*.rs")):
            raise ValueError(f"{key}: Rust test filter is absent from {package}: {test_filter}")
        return
    if command[0] not in ("bash", "python3") or len(command) < 2:
        raise ValueError(f"{key}: expected justrust, bash or python3 guard")
    if command[:3] == ["python3", "-m", "unittest"]:
        return
    script = Path(command[1])
    # Desktop guards may run the shared fork checks from the sibling CLI checkout.
    base = root.parent / "jcode" if script.parts[:2] == ("..", "jcode") else root
    relative = Path(*script.parts[2:]) if base != root else script
    if relative.parts[:1] != ("scripts",) or not (base / relative).resolve().is_relative_to(base / "scripts") or not (base / relative).is_file():
        raise ValueError(f"{key}: guard script does not exist: {script}")


def run(root, commands):
    failed = []
    for key, command in commands.items():
        print(f"{key}: {shlex.join(command)}", flush=True)
        if shutil.which(command[0]) is None:
            print(f"{key}: executable not found: {command[0]}", file=sys.stderr)
            failed.append(key)
            continue
        with tempfile.TemporaryFile(mode="w+t", encoding="utf-8") as log:
            status = subprocess.run(command, cwd=root, stdout=log, stderr=subprocess.STDOUT).returncode
            log.seek(0)
            output = log.read()
        sys.stdout.write(output)
        # Cargo returns success even when the test filter matches no tests.
        if status or (command[0] == "justrust" and not PASSED.search(output)):
            print(f"{key}: guard failed ({status}) or ran no passing test", file=sys.stderr)
            failed.append(key)
    if failed:
        print("Failed fork guards: " + ", ".join(failed), file=sys.stderr)
        return 1
    print(f"Fork guards passed: {len(commands)}")
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", type=Path, default=Path.cwd())
    parser.add_argument("--check", action="store_true", help="validate table and commands without running tests")
    parser.add_argument("--feature", help="run just one feature's guard")
    args = parser.parse_args()
    root = args.repo.resolve()
    try:
        entries = parse((root / "docs/FORK_LEDGER.md").read_text(encoding="utf-8"))
        errors = []
        for key, command in entries.items():
            try:
                validate_guard(root, key, command)
            except ValueError as exc:
                errors.append(str(exc))
        if errors:
            raise ValueError("\n".join(errors))
        if args.feature is not None and args.feature not in entries:
            raise ValueError(f"unknown feature: {args.feature}")
    except (OSError, ValueError) as exc:
        print(f"Fork guards: {exc}", file=sys.stderr)
        return 2
    if args.check:
        print(f"Fork guard table valid: {len(entries)}")
        return 0
    commands = {args.feature: entries[args.feature]} if args.feature else entries
    os.environ.setdefault("RUST_MIN_STACK", "8388608")
    return run(root, commands)


if __name__ == "__main__":
    sys.exit(main())
