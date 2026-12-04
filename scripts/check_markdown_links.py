#!/usr/bin/env python3
"""Check relative Markdown destinations and heading anchors against tracked files."""

import argparse
from collections import Counter
from functools import lru_cache
import os
from pathlib import Path
import re
import subprocess
from urllib.parse import unquote, urlsplit


ROOT = Path(__file__).resolve().parent.parent
FENCE = re.compile(r"^ {0,3}(~{3,}|\x60{3,})")
LINK = re.compile(r"(?<!\\)\]\(\s*(?:<([^>]+)>|((?:[^\s()]|\([^\s()]*\))+))")
DEFINITION = re.compile(r"^ {0,3}\[[^\]]+\]:\s*(?:<([^>]+)>|(\S+))")
HEADING = re.compile(r"^ {0,3}#{1,6}\s+(.*?)\s*#*\s*$")
ANCHOR = re.compile(r"<a\s+(?:name|id)=[\"']([^\"']+)[\"']", re.I)


def git_paths(root, command, *args):
    output = subprocess.check_output(["git", command, "-z", *args], cwd=root)
    return {Path(os.fsdecode(path)) for path in output.split(b"\0") if path}


@lru_cache(maxsize=None)
def prose(path):
    fence = None
    lines = []
    for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        if match := FENCE.match(line):
            marker = match[1]
            if fence is None:
                fence = marker
            elif marker[0] == fence[0] and len(marker) >= len(fence):
                fence = None
        elif fence is None:
            lines.append((number, line))
    return lines


@lru_cache(maxsize=None)
def anchors(path):
    result = set()
    occurrences = Counter()
    previous = ""
    for _, line in prose(path):
        result.update(ANCHOR.findall(line))
        match = HEADING.match(line)
        heading = (match[1] if match else previous.strip()
                   if re.fullmatch(r" {0,3}(?:=+|-+)\s*", line) else "")
        if heading:
            heading = re.sub(r"\[([^\]]+)\]\([^)]+\)", r"\1", heading)
            slug = re.sub(r"[^\w -]", "", heading.lower()).replace(" ", "-")
            suffix = occurrences[slug]
            occurrences[slug] += 1
            result.add(f"{slug}-{suffix}" if suffix else slug)
        previous = line
    return result


def failures(root, docs, tracked):
    directories = {parent for path in tracked for parent in path.parents}
    for doc in sorted(docs):
        for number, line in prose(root / doc):
            for match in (*LINK.finditer(line), *DEFINITION.finditer(line)):
                destination = match[1] or match[2]
                try:
                    url = urlsplit(destination)
                except ValueError:
                    continue
                if url.scheme or url.netloc:
                    continue
                relative = unquote(url.path)
                target = Path(os.path.normpath(doc.parent / relative)) if relative else doc
                if target not in tracked and target not in directories:
                    yield doc, number, destination, "missing tracked target"
                elif (url.fragment and target.suffix.lower() == ".md"
                      and unquote(url.fragment) not in anchors(root / target)):
                    yield doc, number, destination, "missing heading anchor"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--upstream", help="Limit to Markdown docs and skills added since this ref")
    parser.add_argument("paths", nargs="*", type=Path, help="Additional Markdown files to check")
    args = parser.parse_args()
    tracked = git_paths(ROOT, "ls-files", "--cached")
    docs = set(args.paths)
    if args.upstream:
        upstream = git_paths(ROOT, "ls-tree", "-r", "--name-only", args.upstream)
        docs.update(p for p in tracked - upstream if p.suffix.lower() == ".md"
                    and p.parts[0] in {"docs", ".jcode"})
    elif not docs:
        parser.error("provide paths or --upstream")
    if docs - tracked:
        parser.error("all checked documents must be tracked")
    errors = list(failures(ROOT, docs, tracked))
    for doc, line, destination, reason in errors:
        print(f"{doc}:{line}: {reason}: {destination}")
    print(f"Markdown links: {len(docs)} files checked, {len(errors)} broken relative links")
    return bool(errors)


if __name__ == "__main__":
    raise SystemExit(main())
