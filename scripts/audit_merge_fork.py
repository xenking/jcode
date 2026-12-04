#!/usr/bin/env python3
"""Report possible fork losses in a two-parent merge (first parent = fork).

Lines are compared exactly, accounting for copies moved within the same file.
The test census recognizes Rust test attributes and Python test_* functions;
renames and rewrites need manual triage. This report is not a semantic verdict.
"""

import argparse
from collections import Counter
from itertools import groupby
import re
import subprocess


HUNK = re.compile(r"^@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@")
RUST_TEST = re.compile(
    r"(?m)^\s*#\[(?:[\w]+::)*(?:test|rstest|test_case)\b[^\n]*\]\s*"
    r"(?:#\[[^\n]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+(\w+)"
)
PYTHON_TEST = re.compile(r"(?m)^[ \t]*(?:async )?def (test_\w+)\s*\(")


def git(*args):
    return subprocess.check_output(["git", *args]).decode("utf-8", "surrogateescape")


def changed(old, new):
    entries = git("diff", "--no-renames", "--name-status", "-z", old, new).split("\0")
    return dict(zip(entries[1::2], entries[::2]))


def edited_lines(old, new, path):
    patch = git(
        "--literal-pathspecs", "diff", "--no-renames", "--no-ext-diff", "--no-textconv",
        "--no-color", "--unified=0", old, new, "--", path,
    )
    removed, added = {}, {}
    before = after = None
    for line in patch.split("\n"):
        hunk = HUNK.match(line)
        if hunk:
            before, after = map(int, hunk.groups())
        elif before is not None and line.startswith("-"):
            removed[before] = line[1:]
            before += 1
        elif after is not None and line.startswith("+"):
            added[after] = line[1:]
            after += 1
    return removed, added


def missing_lines(base, fork, merge, path):
    _, fork_added = edited_lines(base, fork, path)
    removed, added = edited_lines(fork, merge, path)
    moved = Counter(added.values())
    missing = []
    for number in sorted(fork_added.keys() & removed.keys()):
        text = removed[number]
        if moved[text]:
            moved[text] -= 1
        else:
            missing.append((number, text))
    return missing


def missing_tests(fork, merge, files):
    missing, added = [], Counter()
    for path, status in sorted(files.items()):
        pattern = RUST_TEST if path.endswith(".rs") else PYTHON_TEST if path.endswith(".py") else None
        if pattern is None:
            continue
        old = Counter(pattern.findall(git("show", f"{fork}:{path}"))) if status != "A" else Counter()
        new = Counter(pattern.findall(git("show", f"{merge}:{path}"))) if status != "D" else Counter()
        missing.extend((path, name) for name in (old - new).elements())
        added.update(new - old)
    for path, name in missing:
        if added[name]:
            added[name] -= 1
        else:
            yield path, name


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("merge", help="two-parent merge commit")
    args = parser.parse_args()
    revision = git("rev-parse", "--verify", "--end-of-options", f"{args.merge}^{{commit}}").strip()
    merge, *parents = git("rev-list", "--parents", "-n1", revision).split()
    if len(parents) != 2:
        parser.error("expected exactly two parents, in fork/upstream order")
    fork, upstream = parents
    base = git("merge-base", fork, upstream).strip()
    merged = changed(fork, merge)
    deleted = sorted(path for path in merged if merged[path] == "D")
    shared = changed(base, fork).keys() & changed(base, upstream).keys()
    print(f"merge {merge}\nfork {fork}\nupstream {upstream}\nbase {base}")
    print(f"\nDropped paths ({len(deleted)}):")
    for path in deleted:
        print(path)
    print(f"\nMissing fork additions ({len(shared)} shared paths scanned):")
    lines = hunks = paths = 0
    for path in sorted(shared & merged.keys()):
        missing = missing_lines(base, fork, merge, path)
        if not missing:
            continue
        lines += len(missing)
        paths += 1
        print(f"{path} ({len(missing)} lines):")
        for _, run in groupby(enumerate(missing), key=lambda item: item[1][0] - item[0]):
            hunks += 1
            for _, (number, text) in run:
                print(f"  {number}: {text}")
            print()
    print(f"{lines} missing lines, {hunks} hunks, {paths} paths")
    tests = list(missing_tests(fork, merge, merged))
    print(f"\nMissing test functions ({len(tests)}):")
    for path, name in tests:
        print(f"{path}: {name}")


if __name__ == "__main__":
    main()
