#!/usr/bin/env python3
"""Compare reminder layouts in the last saved compaction window, without printing payloads."""

import argparse
from collections import Counter
from contextlib import closing
from datetime import datetime
from difflib import SequenceMatcher
import json
from pathlib import Path
import sqlite3
import tempfile

from audit_reminders import (
    END, PREFIX, audit, compile_estimator, estimate, print_table, reminder_kind, reminder_text, suffix,
)
def compact(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"), sort_keys=True)


def stamp(value):
    return datetime.fromisoformat(value).timestamp() if value else 0


def message_pieces(blocks):
    for block in blocks:
        match block:
            case {"type": "text", "text": text}:
                yield "text-block", text
            case {"type": "tool_use", "name": name, "input": value}:
                yield "tool", name + compact(value)
            case {"type": "tool_result", "content": text}:
                yield "text", text
            case {"type": "anthropic_thinking", "thinking": text, "signature": signature}:
                yield "reasoning", text
                yield "signature", signature
            case {"type": "reasoning", "text": text}:
                yield "reasoning", text
            case {"type": "openai_reasoning", "id": id}:
                yield "text", id
                yield "encrypted", block.get("encrypted_content") or ""
                yield "text", block.get("status") or ""
                yield from (("reasoning", part) for part in block.get("summary", []))
            case {"type": "provider_native", "item": item}:
                yield "native", compact(item)
            case {"type": "image"}:
                yield "fixed", "1600"
            case {"type": "openai_compaction"}:
                yield "fixed", "8000"
            case {"type": "tool_reference", "tool_name": name}:
                yield "text", name


def checkpoint_rows(session):
    checkpoint = session.get("compaction") or {}
    plan = checkpoint.get("plan_context") or ""
    base = [("text-block", checkpoint.get("summary_text") or "")]
    archive = checkpoint.get("snapcompact") or {}
    base.extend(("text-block", archive[key]) for key in ("index", "decisions") if archive.get(key))
    base.extend(("fixed", "1600") for _ in archive.get("pages", [])[-4:])
    return base, plan


def plan_delta(before, after, revision):
    old, new = before.splitlines(), after.splitlines()
    edits = [(i, j, new[a:b]) for op, i, j, a, b in
             SequenceMatcher(a=old, b=new, autojunk=False).get_opcodes() if op != "equal"]
    recovered = list(old)
    for i, j, lines in reversed(edits):
        recovered[i:j] = lines
    assert recovered == new
    return (f"{PREFIX}## Todo plan delta {revision}\nApply to the previous plan in reverse order. "
            f"Each edit gives the zero-based half-open line range and its replacement.\n{compact(edits)}\n{END}")


def projected_history(session, messages, delta_every):
    plans = {i: text for i, row in enumerate(messages) if (text := reminder_text(row)) is not None
             and reminder_kind(text) == "todo plan"}
    base, checkpoint = checkpoint_rows(session)
    deltas = {}
    previous = checkpoint
    for revision, (i, text) in enumerate(plans.items(), 1):
        if previous and revision % delta_every:
            deltas[i] = plan_delta(previous, text, revision)
        previous = text
    projected = {i: list(message_pieces(row["content"])) for i, row in enumerate(messages)}
    return base, checkpoint, plans, deltas, projected


def replay(binary, session, messages, args):
    base, checkpoint, plans, deltas, projected = projected_history(session, messages, args.delta_every)
    pieces = {("base", 0): base}
    if checkpoint:
        pieces[("checkpoint", 0)] = [("text-block", checkpoint)]
    pieces.update({("row", i): row for i, row in projected.items()})
    pieces.update({("delta", i): [("text-block", text)] for i, text in deltas.items()})
    charges = dict(zip(pieces, estimate(binary, session.get("model"), pieces.values()), strict=True))
    modes = ("old", "replace", "delta", "uncached tail")
    totals = {mode: Counter() for mode in modes}
    previous = {}
    snapshots = {}
    previous_time = None
    latest = ("checkpoint", 0) if checkpoint else None
    skill = None
    invariant_checks = 0
    for index in range(len(messages) + 1):
        row = messages[index] if index < len(messages) else None
        if row is None or row.get("role") == "assistant":
            # A stored assistant response is our evidence that there was a request.
            at = stamp(row.get("timestamp")) if row else 0
            expired = previous_time is None or at - previous_time >= args.ttl
            previous_time = at
            base_rows = [("base", 0)]
            if checkpoint:
                base_rows.append(("checkpoint", 0))
            through = [("row", i) for i in range(index)]
            stable = [key for key in through if key[1] not in plans]
            replace = [key for key in base_rows + through if key in stable or key[0] == "base" or key == latest]
            assert sum(key[0] == "checkpoint" or key[1] in plans and key[0] == "row" for key in replace) == bool(latest)
            assert latest is None or latest in replace
            if row is not None and latest is not None:
                invariant_checks += 1
            mode_rows = {
                "old": (base_rows + through, []),
                "replace": (replace, []),
                "delta": (base_rows + [("delta", i) if i in deltas else ("row", i) for _, i in through], []),
                "uncached tail": ([("base", 0)] + stable, [latest] if latest else []),
            }
            for mode, (cacheable, dynamic) in mode_rows.items():
                if row is None:
                    snapshots[mode] = sum(charges[k] for k in cacheable + dynamic)
                    continue
                cached = 0
                if not expired:
                    for a, b in zip(previous[mode], cacheable):
                        if a != b:
                            break
                        cached += charges[a]
                totals[mode].update(read=cached, write=sum(charges[k] for k in cacheable) - cached,
                                    uncached=sum(charges[k] for k in dynamic))
                previous[mode] = cacheable
        if index in plans:
            latest = ("row", index)
        if row and (text := reminder_text(row)) is not None and reminder_kind(text) == "active skill":
            skill = index

    print(f"Provider response boundaries: {len([row for row in messages if row.get('role') == 'assistant'])}. "
          f"Single-current-plan assertions: {invariant_checks}. Active-skill rows in saved suffix: "
          f"{sum(1 for m in messages if (t := reminder_text(m)) is not None and reminder_kind(t) == 'active skill')}.")
    print("\n| Plan layout | Latest input | Cumulative input | Cache read | Cache write | Uncached tail | Weighted cost |")
    print("|---|---:|---:|---:|---:|---:|---:|")
    for mode, charges_by_kind in totals.items():
        read, write, uncached = (charges_by_kind[k] for k in ("read", "write", "uncached"))
        cost = args.read_weight * read + args.write_weight * write + uncached
        print(f"| {mode} | {snapshots[mode]:,} | {read + write + uncached:,} | {read:,} | "
              f"{write:,} | {uncached:,} | {cost:,.0f} |")
    keep = {key[1] for key in (latest,) if key and key[0] == "row"}
    after = [row for i, row in enumerate(messages) if (i not in plans or i in keep)
             and ((text := reminder_text(row)) is None or reminder_kind(text) != "active skill" or i == skill)]
    print("\n### With one current plan and skill\n")
    print_table(audit(binary, session, after))


def recorded_usage(path, session, messages):
    lo, hi = (m["timestamp"] for m in (messages[0], messages[-1]))
    with closing(sqlite3.connect(f"{path.resolve().as_uri()}?mode=ro", uri=True)) as db:
        requests, cache, uncached = db.execute(
            "SELECT count(*), sum(cached_input), sum(uncached_input) FROM requests "
            "WHERE session_id = ? AND at BETWEEN ? AND ?", (session["id"], lo, hi),
        ).fetchone()
    print(f"\nRecorded provider accounting in timestamp window: {requests:,} requests, "
          f"{cache or 0:,} cached, {uncached or 0:,} uncached (including cache writes if folded into usage).")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("session", type=Path)
    parser.add_argument("--usage-db", type=Path)
    parser.add_argument("--ttl", type=int, default=300)
    parser.add_argument("--delta-every", type=int, default=32)
    parser.add_argument("--read-weight", type=float, default=.1)
    parser.add_argument("--write-weight", type=float, default=1.25)
    args = parser.parse_args()
    if args.delta_every < 1:
        parser.error("--delta-every must be positive")
    session = json.loads(args.session.read_bytes())
    messages = suffix(session)
    print("Estimates, not billed usage. Longest common saved-message prefix between adjacent requests, "
          f"cold start and {args.ttl}s completion gaps. Excludes system/tools/retained user excerpts "
          "and exact provider breakpoint placement; stored assistant boundaries can omit retries. "
          f"Cost weights read/write/uncached = {args.read_weight}/{args.write_weight}/1. "
          "Cache write and uncached tail are both non-read input.\n")
    with tempfile.TemporaryDirectory(prefix="jcode-reminder-estimator-") as temp:
        binary = Path(temp) / "estimate"
        compile_estimator(binary)
        replay(binary, session, messages, args)
    if args.usage_db and messages:
        recorded_usage(args.usage_db, session, messages)


if __name__ == "__main__":
    main()
