#!/usr/bin/env python3
"""Check tracked paths and text for Cyrillic, listed profanity, and private home paths.

Exceptions are exact line hashes, scoped to a path and number of occurrences.
The word list is finite. This does not identify every language or inspect binary assets.
"""

import argparse
import codecs
from collections import Counter
from functools import lru_cache
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess


ROOT = Path(__file__).resolve().parent.parent
ALLOW = "scripts/english_only_allow.json"
WORDS = "scripts/english_only_words.txt"
CYRILLIC = re.compile(r"[\u0400-\u04FF]")
TOKEN = re.compile(r"[^\W_]+")
MAX_TERM_TOKENS = 4
OWNER_NAME = "xenking"
OWNER_HOME_PREFIXES = tuple(f"/{base}/{OWNER_NAME}/" for base in ("Users", "home"))


def word_digests(root):
    lines = (root / WORDS).read_text(encoding="utf-8").splitlines()
    digests = {line for line in lines if line and not line.startswith("#")}
    if not digests or any(not re.fullmatch(r"[0-9a-f]{64}", item) for item in digests):
        raise ValueError("Expected a nonempty dictionary of SHA-256 digests")
    return digests


@lru_cache(maxsize=32768)
def term_digest(term):
    return hashlib.sha256(term.encode("utf-8")).hexdigest()


def has_listed_term(text, digests):
    tokens = list(TOKEN.finditer(text))
    for start, token in enumerate(tokens):
        term = token.group().lower()
        if term_digest(term) in digests:
            return True
        end = token.end()
        for next_token in tokens[start + 1:start + MAX_TERM_TOKENS]:
            if text[end:next_token.start()] != "-":
                break
            term += "-" + next_token.group().lower()
            if term_digest(term) in digests:
                return True
            end = next_token.end()
    return False


def contains_owner_home(text):
    return any(prefix in text for prefix in OWNER_HOME_PREFIXES)


def kinds(text, digests):
    found = []
    if CYRILLIC.search(text):
        found.append("Cyrillic")
    if has_listed_term(text, digests):
        found.append("profanity")
    if contains_owner_home(text):
        found.append("private home path")
    return found


def text_file(data):
    for encoding, signatures in (
        ("utf-32", (codecs.BOM_UTF32_LE, codecs.BOM_UTF32_BE)),
        ("utf-16", (codecs.BOM_UTF16_LE, codecs.BOM_UTF16_BE)),
    ):
        if data.startswith(signatures):
            return data.decode(encoding, errors="replace")
    return None if b"\0" in data else data.decode("utf-8-sig", errors="surrogateescape")


def tracked_paths(root):
    entries = subprocess.check_output(["git", "ls-files", "--stage", "-z"], cwd=root)
    for entry in entries.split(b"\0"):
        if entry:
            meta, path = entry.split(b"\t", 1)
            mode, _, stage = meta.split()
            if stage == b"0":
                yield os.fsdecode(path), mode


def hits(root):
    profanity = word_digests(root)
    for name, mode in tracked_paths(root):
        if found := kinds(name, profanity):
            yield name, 0, name, found
        path = root / name
        if mode == b"160000" or not (path.is_file() or path.is_symlink()):
            continue
        text = os.readlink(path) if path.is_symlink() else text_file(path.read_bytes())
        if text is not None:
            for number, line in enumerate(text.splitlines(), 1):
                if found := kinds(line, profanity):
                    yield name, number, line, found


def line_digest(line):
    return hashlib.sha256(line.encode("utf-8", errors="surrogateescape")).hexdigest()


def read_allowlist(root):
    counts = {}
    for entry in json.loads((root / ALLOW).read_text(encoding="utf-8")):
        path, digest, count, reason = (entry[k] for k in ("path", "sha256", "count", "reason"))
        key = path, digest
        if (key in counts or not re.fullmatch(r"[0-9a-f]{64}", digest)
                or type(count) is not int or count < 1 or not reason.strip()):
            raise ValueError(f"Invalid or duplicate exception for {path!r}")
        counts[key] = count
    return counts


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=ROOT, help="Git worktree to check")
    parser.add_argument("--inventory", action="store_true", help="Report all hits as JSON without printing lines")
    args = parser.parse_args()
    allowed = read_allowlist(args.root)
    seen = Counter()
    rejected = 0
    for path, number, text, found in hits(args.root):
        digest = line_digest(text)
        key = path, digest
        seen[key] += 1
        accepted = "private home path" not in found and seen[key] <= allowed.get(key, 0)
        display_path = "[redacted path]" if contains_owner_home(path) else path
        if args.inventory:
            print(json.dumps(dict(path=display_path, line=number, sha256=digest, kinds=found, allowed=accepted)))
        elif not accepted:
            print(f"{display_path}:{number}: {', '.join(found)} ({digest})")
        rejected += not accepted
    stale = {key: count - seen[key] for key, count in allowed.items() if count > seen[key]}
    if not args.inventory:
        for (path, digest), count in stale.items():
            print(f"{path}: remove {count} unused exception(s) for {digest}")
        print(f"English-only check: {rejected} unallowlisted, {sum(seen.values()) - rejected} allowed")
    return int(bool(rejected or stale))


if __name__ == "__main__":
    raise SystemExit(main())
