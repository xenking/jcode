#!/usr/bin/env python3
"""Audit the provider-visible suffix of saved sessions without printing their text."""

import argparse
from collections import defaultdict
import json
from pathlib import Path
import statistics
import subprocess
import tempfile


PREFIX = "<system-reminder>\n"
END = "</system-reminder>"
PLAN = "## Current todo plan\n"
SKILL = "# Active Skill\n"
SKILL_KINDS = {"active skill", "late skill"}
NON_CONVERSATION = SKILL_KINDS | {"late MCP"}


def reminder_text(message):
    # Context breakdown matches projected user text against persisted system rows.
    content = message.get("content", [])
    if (message.get("role"), message.get("display_role")) != ("user", "system"):
        return None
    if len(content) == 1 and content[0].get("type") == "text":
        return content[0]["text"]
    return None


def reminder_kind(text):
    body = text.removeprefix(PREFIX)
    if text.startswith(PREFIX):
        if body.startswith(SKILL):
            return "active skill"
        if body.startswith("New skills were installed."):
            return "late skill"
        if body.startswith("New MCP tools are available."):
            return "late MCP"
    if body.startswith(PLAN):
        return "todo plan"
    if body.startswith(("🐝 **Swarm await ", "A swarm await you started ")):
        return "swarm await"
    if body.startswith("You have ") and " incomplete todo" in body.split("\n", 1)[0]:
        return "todo followup"
    if body.startswith(("[Background", "Background task")):
        return "background task"
    if body.startswith("# Session Context"):
        return "session context"
    if body.startswith(("Agent ", "A worker has reported back.")):
        return "worker delivery"
    return "other"


def suffix(session):
    checkpoint = session.get("compaction") or {}
    return session["messages"][checkpoint.get("compacted_count", 0):]


def compile_estimator(output):
    source = Path(__file__).with_name("reminder_token_estimate.rs")
    subprocess.run(["rustc", "--edition=2024", "-O", str(source), "-o", str(output)], check=True)


def estimate(binary, model, rows):
    wire = bytearray()
    for pieces in rows:
        for kind, value in pieces:
            data = value.encode()
            wire.extend(f"{kind} {len(data)}\n".encode())
            wire.extend(data)
        wire.extend(b"end 0\n")
    result = subprocess.run([binary, model or ""], input=wire, stdout=subprocess.PIPE, check=True)
    return list(map(int, result.stdout.splitlines()))


def audit(binary, session, messages):
    reminders = [text for m in messages if (text := reminder_text(m)) is not None]
    charges = estimate(binary, session.get("model"), [[("text-block", t)] for t in reminders])
    groups = defaultdict(list)
    seen = set()
    lines_seen = set()
    for text, tokens in zip(reminders, charges, strict=True):
        lines = text.splitlines(keepends=True)
        groups[reminder_kind(text)].append((
            tokens,
            len(text.encode()),
            len(text.encode()) if text in seen else 0,
            sum(len(line.encode()) for line in lines if line in lines_seen),
        ))
        seen.add(text)
        lines_seen.update(lines)
    return groups


def print_table(groups):
    print("| Kind | Tokens | Count | Median tokens | UTF-8 bytes | Whole repeat bytes | Repeat-line bytes |")
    print("|---|---:|---:|---:|---:|---:|---:|")
    for kind, rows in sorted(groups.items(), key=lambda pair: -sum(r[0] for r in pair[1])):
        tokens, size, repeat, line_repeat = map(sum, zip(*rows))
        print(f"| {kind} | {tokens:,} | {len(rows):,} | {statistics.median(r[0] for r in rows):,g} | "
              f"{size:,} | {repeat:,} | {line_repeat:,} |")
    bucket = sum(row[0] for kind, rows in groups.items() if kind not in NON_CONVERSATION for row in rows)
    all_tokens = sum(row[0] for rows in groups.values() for row in rows)
    print(f"\nInjected reminders: {bucket:,} tokens. All injected system rows: {all_tokens:,} tokens.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("sessions", nargs="+", type=Path)
    args = parser.parse_args()
    print("Saved active suffix only. Whole repeats require byte equality. Repeat lines are an "
          "exact-line lower bound including framing, not a substring search. Skills and MCP "
          "are separate categories in Context breakdown. Generated checkpoint fields and "
          "unflushed journal rows are not saved system rows.\n")
    with tempfile.TemporaryDirectory(prefix="jcode-reminder-estimator-") as temp:
        binary = Path(temp) / "estimate"
        compile_estimator(binary)
        for path in args.sessions:
            session = json.loads(path.read_bytes())
            messages = suffix(session)
            print(f"\n### {path.stem} ({len(messages):,}/{len(session['messages']):,} rows)\n")
            print_table(audit(binary, session, messages))


if __name__ == "__main__":
    main()
