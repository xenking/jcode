#!/usr/bin/env python3
"""Compare reminder layouts in the last saved compaction window, without printing payloads."""

import argparse
from collections import Counter
from contextlib import closing
from datetime import datetime
from difflib import SequenceMatcher
import json
from pathlib import Path
import re
import sqlite3
import tempfile

from audit_reminders import (
    END, PREFIX, audit, compile_estimator, estimate, print_table, reminder_kind, reminder_text, suffix,
)
def compact(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"), sort_keys=True)


def stamp(value):
    return datetime.fromisoformat(value).timestamp() if value else 0


REPORTS = "\nRecent outputs:\n"
STATUS = re.compile(r"^  ([✓✗]) (.+) \(([^()\n]+)\)$")
REPORT = re.compile(r"(?m)^--- (.+) \(([^()\n]+)\) ---\n")
FINISHED = "🐝 **Swarm await finished**"
PENDING = "🐝 **Swarm await still pending**"
FINAL_REPORT = "\n\nFinal response:\n"
REPEATED_REPORT = "Same report as above."
WORKER = re.compile(r"^Agent (.+) (?:finished their work and is ready for more|finished with status failed|stopped|crashed while working|completed their work)\.$")
GUIDANCE = {
    "A swarm await you started just resolved. Review the result and continue if useful.",
    "A swarm await you started is still pending. Check on the members, reassign or stop stuck work, and keep waiting only if it is still useful.",
    "A worker has reported back. Integrate its result and check the remaining todo plan. Reassign available workers to actionable work, or explicitly stop them if no work remains. Do not end coordination with an unfinished actionable plan just because this worker finished its chunk. Respect user cancellation and genuine external blockers.",
}


def repeated_guidance(messages):
    seen = set()
    for i, row in enumerate(messages):
        if (text := reminder_text(row)) and text.startswith(PREFIX) and text.endswith("\n" + END):
            body = text.removeprefix(PREFIX).removesuffix("\n" + END)
            if body in GUIDANCE:
                if body in seen:
                    yield i
                seen.add(body)


def compact_roster(title, summary, roster):
    done = [name for marker, name, _ in roster if marker == "✓"]
    pending = [f"{name} ({status})" for marker, name, status in roster if marker == "✗"]
    plural = "" if len(done) == 1 else "s"
    names = ", ".join(done)
    elapsed = re.fullmatch(r"Await incomplete\. Still waiting after ([0-9]+) min: (.*)", summary)
    if title == FINISHED and summary == f"Await satisfied. Matched {len(done)} member{plural}: {names}":
        head = f"{title} (matched)"
    elif title == FINISHED and len(done) == len(roster) and summary == f"All members done. All {len(done)} members are done: {names}":
        head = f"{title} (all done)"
    elif title == FINISHED and pending and summary == f"Await incomplete. Timed out. Still waiting on: {', '.join(pending)}":
        head = f"{title} (timed out)"
    elif title == PENDING and elapsed and elapsed[2] == f"{len(done)} of {len(roster)} member(s) finished. The await keeps running.":
        head = f"{title} after {elapsed[1]} min."
    else:
        head = f"{title}\n\n{summary}"
    groups = {}
    for marker, name, status in roster:
        groups.setdefault((marker, status), []).append(name)
    return head + "\n" + "".join(f"{marker} {status}: {', '.join(members)}\n"
                                for (marker, status), members in groups.items())


def compact_notice(text, previous):
    before, sep, report = text.partition(FINAL_REPORT)
    fallback = "\n\nIntegrate results. Continue actionable work or stop idle workers."
    body = report.removesuffix(fallback).strip()
    if sep and before and body and (worker := WORKER.fullmatch(before.splitlines()[0])):
        status, prior = previous.get(worker[1], (None, None))
        previous[worker[1]] = (status, body)
        if prior == body:
            return before + sep + REPEATED_REPORT + (fallback if report.endswith(fallback) else "")
        return text
    if not text.startswith((FINISHED, PENDING)):
        return text
    head, sep, tail = text.partition(REPORTS)
    before, found, roster_text = head.partition("\nMember statuses:\n")
    title, _, summary = before.rstrip().partition("\n\n")
    matches = [STATUS.fullmatch(line) for line in roster_text.rstrip().splitlines()]
    if not found or not matches or not all(matches):
        return text
    roster = [row.groups() for row in matches]
    statuses = {name: status for _, name, status in roster}
    if len(statuses) != len(roster) or any(c in name + status for _, name, status in roster for c in ",:"):
        return text
    entries = list(REPORT.finditer(tail))
    if sep and tail and (not entries or tail[:entries[0].start()].strip()):
        return text
    reports = {}
    for index, entry in enumerate(entries):
        label, status = entry.groups()
        if label in reports or statuses.get(label) != status:
            return text
        end = entries[index + 1].start() if index + 1 < len(entries) else len(tail)
        reports[label] = tail[entry.end():end]
    keep = []
    for label, report in reports.items():
        status = statuses[label]
        prior_status, prior_report = previous.get(label, (None, None))
        if report.strip() != prior_report:
            keep.append(f"{label}:\n{report}")
        elif prior_status is not None and prior_status != status:
            keep.append(f"{label}: {REPEATED_REPORT}\n")
        previous[label] = (status, report.strip())
    for label, status in statuses.items():
        previous[label] = (status, previous.get(label, (None, None))[1])
    return compact_roster(title, summary, roster) + (REPORTS + "\n" + "".join(keep) if keep else "")


def projected_await_rows(messages):
    previous = {}
    for row in messages:
        if (text := reminder_text(row)) is not None and reminder_kind(text) in {"swarm await", "worker delivery"}:
            new = compact_notice(text, previous)
            if new != text:
                row = {**row, "content": [{**row["content"][0], "text": new}]}
        yield row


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
    shaped_await = {}
    redundant_guidance = set(repeated_guidance(messages))
    for i, (before, after) in enumerate(zip(messages, projected_await_rows(messages), strict=True)):
        if before is not after:
            key = ("await", i)
            pieces[key] = list(message_pieces(after["content"]))
            shaped_await[i] = key
    cutoff = (session.get("compaction") or {}).get("compacted_count", 0)
    pinned_before_cutoff = next((text for row in reversed(session["messages"][:cutoff])
                                 if (text := reminder_text(row)) is not None
                                 and reminder_kind(text) == "active skill"), None)
    if pinned_before_cutoff:
        pieces[("skill", -1)] = [("text-block", pinned_before_cutoff)]
    charges = dict(zip(pieces, estimate(binary, session.get("model"), pieces.values()), strict=True))
    modes = ("old", "replace", "delta", "uncached tail", "all projected", "delta + same cleanup")
    totals = {mode: Counter() for mode in modes}
    previous = {}
    snapshots = {}
    previous_time = None
    latest = ("checkpoint", 0) if checkpoint else None
    skill = ("skill", -1) if pinned_before_cutoff else None
    skill_text = pinned_before_cutoff
    skill_rows = set()
    invariant_checks = 0
    skill_checks = 0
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
            projected_stable = [shaped_await.get(key[1], key) for key in stable
                                if (key[1] not in skill_rows or key == skill)
                                and key[1] not in redundant_guidance]
            if skill and skill[0] == "skill":
                projected_stable.insert(0, skill)
            clean_rows = {key[1]: key for key in projected_stable if key[1] >= 0}
            clean_delta = []
            for key in through:
                i = key[1]
                if i in plans:
                    clean_delta.append(("delta", i) if i in deltas else key)
                elif i in clean_rows:
                    clean_delta.append(clean_rows[i])
            if skill and skill[0] == "skill":
                clean_delta.insert(0, skill)
            mode_rows = {
                "old": (base_rows + through, []),
                "replace": (replace, []),
                "delta": (base_rows + [("delta", i) if i in deltas else ("row", i) for _, i in through], []),
                "uncached tail": ([("base", 0)] + stable, [latest] if latest else []),
                "all projected": ([("base", 0)] + projected_stable, [latest] if latest else []),
                "delta + same cleanup": (base_rows + clean_delta, []),
            }
            prefix, tail = mode_rows["all projected"]
            actual_plan = []
            actual_skill = []
            for key in prefix + tail:
                kind, i = key
                if kind == "checkpoint" or kind == "delta" or (kind == "row" and i in plans):
                    actual_plan.append(key)
                if kind == "skill" or (kind == "row" and i in skill_rows):
                    actual_skill.append(key)
            assert actual_plan == ([latest] if latest else []), (index, "current plan", actual_plan, latest)
            assert actual_skill == ([skill] if skill else []), (index, "current skill", actual_skill, skill)
            if row is not None:
                invariant_checks += int(latest is not None)
                skill_checks += int(skill is not None)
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
            skill_rows.add(index)
            if text != skill_text:
                skill = ("row", index)
                skill_text = text

    print(f"Provider response boundaries: {len([row for row in messages if row.get('role') == 'assistant'])}. "
          f"Single-current-plan assertions: {invariant_checks}. Single-current-skill assertions: {skill_checks}. "
          f"Active-skill rows in saved suffix: {len(skill_rows)}.")
    print("\n| Plan layout | Latest input | Cumulative input | Cache read | Cache write | Uncached tail | Weighted cost |")
    print("|---|---:|---:|---:|---:|---:|---:|")
    for mode, charges_by_kind in totals.items():
        read, write, uncached = (charges_by_kind[k] for k in ("read", "write", "uncached"))
        cost = args.read_weight * read + args.write_weight * write + uncached
        print(f"| {mode} | {snapshots[mode]:,} | {read + write + uncached:,} | {read:,} | "
              f"{write:,} | {uncached:,} | {cost:,.0f} |")
    keep = {key[1] for key in (latest,) if key and key[0] == "row"}
    after = [row for i, row in enumerate(messages) if (i not in plans or i in keep)
             and (i not in skill_rows or ("row", i) == skill)]
    if skill == ("skill", -1):
        after.insert(0, {"role": "user", "display_role": "system",
                         "content": [{"type": "text", "text": pinned_before_cutoff}]})
    print("\n### With one current plan and skill\n")
    print_table(audit(binary, session, after))
    print("\n### Also compact await rosters, report redelivery, and repeated static guidance\n")
    repeats = set(repeated_guidance(after))
    print_table(audit(binary, session, (row for i, row in enumerate(projected_await_rows(after)) if i not in repeats)))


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
