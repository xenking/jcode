# /// script
# requires-python = ">=3.11"
# dependencies = ["tiktoken==0.14.0"]
# ///
"""Replay archived tool history without executing calls or printing their payloads.

The boundary ceiling is intentionally optimistic: it ignores the protected token
window, failures and the live minimum-savings gate. It can reject an estimate,
not prove actual savings. A hypothetical cold boundary after the corpus is a
separate scenario, never counted as a boundary in the recorded provider requests.
"""

import argparse
from collections import Counter
from contextlib import closing
from datetime import datetime, timedelta
import hashlib
import json
from pathlib import Path
import re
import sqlite3

import tiktoken


AGED_TOOLS = {"bash", "bg", "read", "batch", "codemode"}
PREVIEW_BUDGET = 800
RESULTS_TO_KEEP = 10
WAIT_GUIDANCE = (
    "While this task runs, try to make progress on other useful work that does not depend on its result. "
    "If nothing independent remains, wait for completion rather than repeatedly polling. "
    "Do not duplicate the running task or change inputs it is still using."
)
TODO_FOOTER = "(Descriptions and history omitted; call todo with no changes to read them.)"
# Later copies keep these pointers; the request restores the paragraph when
# compaction folds every full copy, which this window-free replay never does.
POINTERS = {
    WAIT_GUIDANCE: "(Same background-task guidance as above.)",
    TODO_FOOTER: "(Descriptions omitted as above.)",
}
LANE_HEADER = "\n\nAuthoritative assigned todo lane:\n"


def dedup_result_instruction(text, tool, seen):
    # Only native status wrappers qualify, not arbitrary read/bash payloads.
    if text.startswith("[") and tool == "todo":
        paragraph = TODO_FOOTER
    elif text.startswith("Command started in background as requested.\n") or (
        "\nTask ID: " in text and "\nOutput file: " in text and "\nStatus file: " in text
    ) or (text.startswith("Tool '") and "' was moved to background " in text):
        paragraph = WAIT_GUIDANCE
    else:
        return text
    start = text.find(f"\n{paragraph}")
    end = start + len(paragraph) + 1
    if start < 0 or (end < len(text) and text[end] != "\n"):
        return text
    if paragraph not in seen:
        seen.add(paragraph)
        return text
    return text[:start].rstrip("\n") + "\n\n" + POINTERS[paragraph] + text[end:]


def dedup_assigned_lane(text):
    message, marker, lane = text.partition(LANE_HEADER)
    if marker and lane.endswith(f": {message}"):
        row, _, _ = lane[:-len(message)].rpartition("\n")
        if row and lane[len(row) + 1:].startswith("- ["):
            return message + marker + lane[:-len(message) - 2]
    return text


def todo_delta(text, prior, args):
    """Project a historical write into the proposed receipt, retaining notes."""
    try:
        rows, end = json.JSONDecoder().raw_decode(text.lstrip())
    except ValueError:
        return text, prior
    if not isinstance(rows, list) or any(not isinstance(row, dict) or "name" not in row for row in rows):
        return text, prior
    rows_by_name = {row["name"]: row for row in rows}
    if len(rows_by_name) != len(rows):
        return text, None
    tail = text.lstrip()[end:]
    plan = re.search(r"(?ms)^Plan:\n(.*?)(?=\n\n|\Z)", tail)
    plan_text = plan[0] if plan else None
    state = rows_by_name, plan_text
    if not prior or not isinstance(args, dict) or not any(
        key in args and args[key] is not None for key in ("add", "update", "cancel", "goals", "plan", "phases", "remove", "todos")
    ):
        return text, state
    old, old_plan = prior
    receipt = {
        "changed": [row for name, row in rows_by_name.items() if old.get(name) != row],
        "removed": [name for name in old if name not in rows_by_name],
        "plan_changed": plan_text != old_plan,
        "snapshot": f"result:{digest(text)}",
    }
    open_rows = [name for name, row in rows_by_name.items() if row.get("status") not in ("completed", "cancelled")]
    open_rows.sort(key=lambda name: rows_by_name[name].get("status") != "in_progress")
    open_items = {}
    for name in open_rows[:10]:
        open_items.setdefault(rows_by_name[name].get("status"), []).append(name)
    receipt["open"] = open_items
    if len(open_rows) > 10:
        receipt["open_more"] = len(open_rows) - 10
    previous_order = [name for name in old if name in rows_by_name]
    current_order = [name for name in rows_by_name if name in old]
    if previous_order != current_order:
        receipt["order_changed"] = True
    if plan:
        tail = tail[:plan.start()].rstrip() + tail[plan.end():]
    tail = tail.replace(f"\n\n{TODO_FOOTER}", "")
    return f"Todo delta:\n{compact(receipt)}\nUse read_result to open the snapshot.{tail}", state


OPTIONAL_TOOL_FIELDS = {
    "bash": {"timeout", "run_in_background", "notify", "wake", "stall_wake_seconds", "justification"},
    "bg": {
        "task_id", "task_ids", "latest", "session_only", "status_filter", "max_age_hours",
        "dry_run", "notify", "wake", "stall_wake_seconds", "max_wait_seconds", "return_on_progress",
        "wait_mode", "tail_lines", "lines", "include_output_preview", "graceful_timeout_ms",
    },
}


def omit_tool_defaults(tool, args):
    optional = OPTIONAL_TOOL_FIELDS.get(tool)
    if not optional or not isinstance(args, dict):
        return args
    return {
        key: value for key, value in args.items()
        if not (key in optional and value is None)
        and not (tool == "bash" and key == "run_in_background" and value is False)
    }


def stamp(value):
    return datetime.fromisoformat(value).timestamp() if value else 0


def digest(value):
    return hashlib.sha256(value.encode()).hexdigest()


def compact(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"), sort_keys=True)


def load_journal(session, journal):
    seen = {message["id"] for message in session["messages"]}
    if journal.is_file():
        for line in journal.read_bytes().splitlines():
            row = json.loads(line)
            for message in row.get("append_messages", []):
                if message["id"] not in seen:
                    seen.add(message["id"])
                    session["messages"].append(message)
            session.setdefault("replay_events", []).extend(row.get("append_replay_events", []))


def recorded_boundaries(requests, session, openai_min_ttl, claude_min_ttl):
    # Usage is recorded at response completion. Completion-to-completion gaps
    # overstate idle time, useful for ruling out (not proving) a cache expiry.
    cold = []
    for old, new in zip(requests, requests[1:]):
        provider = old[1].lower()
        if "openai" in provider:
            ttl = openai_min_ttl
        elif provider in {"anthropic", "claude"}:
            ttl = claude_min_ttl
        else:
            continue
        if new[0] - old[0] >= ttl:
            cold.append(new[0])
    # Count all compaction dividers, including a no-op notice, rather than
    # omitting a possible checkpoint based on optional event fields.
    checkpoints = [
        stamp(event["timestamp"])
        for event in session.get("replay_events", [])
        if event.get("event") == "compaction"
    ]
    return cold, checkpoints


def count_history(session, lo, hi, count):
    calls, results = {}, []
    categories = Counter(arguments=0, results=0, reminders=0)
    saved_arguments = Counter()
    saved_instructions = Counter()
    seen = set()
    todo_state = None
    todo_savings = Counter(writes=0, saved=0)
    short_result_example = None
    for message in session["messages"]:
        time = stamp(message.get("timestamp"))
        if not lo <= time <= hi:
            continue
        for block in message.get("content", []):
            kind = block["type"]
            if kind == "tool_use":
                name, args = block["name"], block.get("input")
                if name == "exec" and isinstance(args, dict):
                    args = args.get("code", args)
                tokens = count(args if name == "exec" and isinstance(args, str) else compact(args))
                calls[block["id"]] = (name, args, tokens)
                categories["arguments"] += tokens
                if name in OPTIONAL_TOOL_FIELDS:
                    saved_arguments[name] += tokens - count(compact(omit_tool_defaults(name, args)))
            elif kind == "tool_result" and block["tool_use_id"] in calls:
                output = block["content"]
                text = output if isinstance(output, str) else compact(output)
                name, args, argument_tokens = calls[block["tool_use_id"]]
                size = count(text)
                if name in ("exec", "codemode") and 55 <= size <= 80 and (
                    not short_result_example or argument_tokens > short_result_example["argument_tokens"]
                ):
                    short_result_example = {"argument_tokens": argument_tokens, "result_tokens": size}
                categories["results"] += size
                error = bool(block.get("is_error"))
                results.append((time, name, size, error))
                if not error:
                    shaped = dedup_result_instruction(text, name, seen)
                    saved_instructions["results"] += size - count(shaped) if shaped != text else 0
                    if name == "todo":
                        delta, todo_state = todo_delta(text, todo_state, args)
                        if delta != text and count(delta) < size:
                            todo_savings["writes"] += 1
                            todo_savings["saved"] += size - count(delta)
            elif kind == "text" and message.get("role") == "user":
                body = block["text"]
                if body.startswith("<system-reminder>"):
                    categories["reminders"] += count(body)
                elif LANE_HEADER in body:
                    projected = dedup_assigned_lane(body)
                    saved_instructions["lane"] += count(body) - count(projected) if projected != body else 0
    return categories, results, saved_arguments, saved_instructions, todo_savings, short_result_example


def boundary_ceiling(results, boundary):
    aged = [result for result in results if result[0] <= boundary][:-RESULTS_TO_KEEP]
    sizes = [size for _, name, size, _ in aged if name in AGED_TOOLS and size > PREVIEW_BUDGET]
    return len(sizes), sum(sizes), sum(size - PREVIEW_BUDGET for size in sizes)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, required=True, help="Jcode home to read, never written")
    parser.add_argument("--workspace", type=Path, required=True, help="Workspace recorded in the snapshots")
    parser.add_argument("--end", type=datetime.fromisoformat, required=True)
    parser.add_argument("--days", type=int, default=7)
    parser.add_argument("--openai-min-ttl", type=int, default=660)
    parser.add_argument("--claude-min-ttl", type=int, default=300)
    parser.add_argument("--pressure-tokens", type=int, default=250_000,
                        help="simulate one rewrite before the request following this measured size")
    parser.add_argument(
        "--minimum-savings", nargs=2, metavar=("SESSION_FINGERPRINT", "TOKENS"),
        help="fail if even a zero-cost receipt could not reach TOKENS at recorded boundaries",
    )
    args = parser.parse_args()
    if args.end.utcoffset() is None:
        parser.error("--end must include a timezone offset")
    start, end = args.end - timedelta(days=args.days), args.end
    lo, hi = start.timestamp(), end.timestamp()
    encoding = tiktoken.get_encoding("o200k_base")

    def count(value):
        return len(encoding.encode_ordinary(value))

    db = args.root / "request-usage-v1.sqlite3"
    workspace = str(args.workspace.resolve()).casefold()
    report = {}
    with closing(sqlite3.connect(":memory:")) as usage:
        # Backup a consistent view. An immutable connection to a live SQLite
        # file can read mismatched pages if another process checkpoints it.
        with closing(sqlite3.connect(f"{db.resolve().as_uri()}?mode=ro", uri=True)) as source:
            source.backup(usage)
        for path in sorted((args.root / "sessions").glob("session_*.json")):
            if path.stat().st_mtime < lo:
                continue
            try:
                session = json.loads(path.read_bytes())
            except json.JSONDecodeError:
                continue
            if not session.get("working_dir") or str(Path(session["working_dir"]).resolve()).casefold() != workspace:
                continue
            load_journal(session, path.with_suffix(".journal.jsonl"))
            categories, results, saved_arguments, saved_instructions, todo_savings, example = count_history(session, lo, hi, count)
            if not categories["arguments"]:
                continue
            requests = [
                (stamp(at), provider, model, cached, uncached)
                for at, provider, model, cached, uncached in usage.execute(
                    "SELECT at, provider, model, cached_input, uncached_input FROM requests "
                    "WHERE session_id = ? AND at BETWEEN ? AND ? ORDER BY at",
                    (session["id"], start.isoformat(), end.isoformat()),
                )
            ]
            cold, checkpoints = recorded_boundaries(requests, session, args.openai_min_ttl, args.claude_min_ttl)
            boundaries = [t for t in cold + checkpoints if lo <= t <= hi]
            changed, zero_cost, saved = (
                boundary_ceiling(results, max(boundaries)) if boundaries else (0, 0, 0)
            )
            end_candidates, end_original, end_saved = boundary_ceiling(results, hi)
            pressure = next((i for i, (_, _, _, c, u) in enumerate(requests[:-1])
                             if c + u >= args.pressure_tokens), None)
            pressure_projection = None
            if pressure is not None:
                at = requests[pressure][0]
                _, gross, reduced = boundary_ceiling(results, at)
                _, _, _, next_cached, next_uncached = requests[pressure + 1]
                pressure_projection = {
                    "after_request": pressure + 1,
                    "eligible_tokens": gross,
                    "saved_at_800": reduced,
                    "next_request_orig_cached": next_cached,
                    "next_request_orig_uncached": next_uncached,
                    "worst_case_extra_uncached": max(0, next_cached - reduced),
                }
            report[digest(session["id"])[:12]] = {
                "before": categories,
                "after_at_800_ceiling": {**categories, "results": categories["results"] - saved},
                "after_optional_args_projection": {
                    **categories, "arguments": categories["arguments"] - saved_arguments.total(),
                },
                "optional_args_saved_by_tool": saved_arguments,
                "dedup_saved_by_category": saved_instructions,
                "todo_delta_projection": todo_savings,
                "pressure_projection": pressure_projection,
                "short_tool_result_example": example,
                "requests": len(requests),
                "provider_models": sorted({(p, m) for _, p, m, _, _ in requests}),
                "cached_input": sum(c for _, _, _, c, _ in requests),
                "uncached_input": sum(u for _, _, _, _, u in requests),
                "requests_with_cache_reads": sum(c > 0 for _, _, _, c, _ in requests),
                "longest_response_gap_secs": round(max((b[0] - a[0] for a, b in zip(requests, requests[1:])), default=0), 3),
                "cold_gap_candidates": len(cold),
                "checkpoint_events": sum(lo <= t <= hi for t in checkpoints),
                "candidates_at_latest_observed_boundary": changed,
                "zero_receipt_cost_upper_bound": zero_cost,
                "hypothetical_end_boundary": {
                    "candidates": end_candidates,
                    "original_tokens": end_original,
                    "saved_at_800": end_saved,
                },
                "recorded_read_results": sum(name == "read_result" for _, name, _, _ in results),
                "recorded_error_results": sum(error for _, _, _, error in results),
            }
    print(json.dumps(report, indent=2, sort_keys=True))
    if args.minimum_savings:
        fingerprint, target = args.minimum_savings
        if fingerprint not in report:
            parser.error("session fingerprint not found in replay corpus")
        bound = report[fingerprint]["zero_receipt_cost_upper_bound"]
        if bound < int(target):
            parser.exit(1, f"ISSUES {fingerprint}: recorded-boundary upper bound {bound} < {target} tokens\n")


if __name__ == "__main__":
    main()
