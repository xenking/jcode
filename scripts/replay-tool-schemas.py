#!/usr/bin/env python3
"""Validate saved successful tool uses with the production registry validator.

Pass --test-binary from `justrust test -p jcode-app-core --lib --no-run`.
Session contents travel only through that local binary's stdin.
No arguments, tool results, or session identifiers are printed or copied to disk.
"""

import argparse
import datetime as dt
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile


def read_sessions(directory, cutoff, until, emit):
    scanned = unreadable = successful = unflagged_errors = 0
    names = set()
    for path in sorted(directory.glob("session_*.json")):
        try:
            if not cutoff <= path.stat().st_mtime <= until:
                continue
            scanned += 1
            messages = json.loads(path.read_bytes())["messages"]
        except (OSError, UnicodeError, ValueError, TypeError, KeyError):
            unreadable += 1
            continue
        results = {}
        calls = {}
        for message in messages:
            for block in message.get("content", []):
                if not isinstance(block, dict):
                    continue
                if block.get("type") == "tool_use" and isinstance(block.get("name"), str):
                    calls[block["id"]] = block
                elif block.get("type") == "tool_result":
                    results[block["tool_use_id"]] = block
        for call_id, call in calls.items():
            result = results.get(call_id)
            if result is None or result.get("is_error") is True:
                continue
            # Older MCP management returned a textual error in a success envelope.
            if (call["name"] == "mcp" and
                    str(result.get("content", "")).startswith("Unknown action:")):
                unflagged_errors += 1
                continue
            names.add(call["name"])
            successful += 1
            emit({"record": "call", "name": call["name"], "input": call.get("input")})
    return {"sessions": scanned, "unreadable_sessions": unreadable,
            "successful_calls": successful, "distinct_historical_routes": len(names),
            "unflagged_mcp_errors": unflagged_errors}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--home", type=Path, default=Path.home() / ".jcode")
    parser.add_argument("--days", type=int, default=7)
    parser.add_argument("--until", type=dt.datetime.fromisoformat,
                        help="Fix the window end at this ISO 8601 timestamp for repeatable runs")
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--test-binary", type=Path, help="A local jcode_app_core test executable")
    mode.add_argument("--scan-only", action="store_true", help="Count paired successful calls without validating")
    args = parser.parse_args()
    if args.days < 1:
        parser.error("--days must be positive")
    sessions = args.home / "sessions"
    if not sessions.is_dir():
        parser.error("session directory not found")
    end = args.until or dt.datetime.now(dt.timezone.utc)
    start = end - dt.timedelta(days=args.days)
    window = {"window_start": start.isoformat(), "window_end": end.isoformat()}
    if args.scan_only:
        counts = read_sessions(sessions, start.timestamp(), end.timestamp(), lambda _: None)
        print(json.dumps(counts | window))
        return int(counts["unreadable_sessions"] > 0)
    cache_path = args.home / "mcp-schema-cache.json"
    catalog = []
    if cache_path.is_file():
        try:
            cache = json.loads(cache_path.read_bytes())
            for server, entry in cache.get("servers", {}).items():
                catalog.extend((server, tool) for tool in entry.get("tools", []))
        except (OSError, UnicodeError, ValueError, TypeError):
            print("MCP schema cache unreadable; replaying built-in definitions only", file=sys.stderr)
    command = [str(args.test_binary.resolve()), "replay_tool_schema_history", "--ignored", "--nocapture"]
    with tempfile.TemporaryDirectory(prefix="jcode-tool-replay-") as scratch:
        temp = Path(scratch)
        (temp / "home").mkdir(mode=0o700)
        (temp / "tmp").mkdir(mode=0o700)
        env = {**os.environ, "JCODE_HOME": str(temp / "home"), "TMPDIR": str(temp / "tmp"),
               "JCODE_TEST_SESSION": "1"}
        with subprocess.Popen(command, stdin=subprocess.PIPE, text=True,
                              cwd=Path(__file__).resolve().parents[1], env=env) as process:
            def emit(record):
                process.stdin.write(json.dumps(record, separators=(",", ":")) + "\n")
            try:
                emit({"record": "catalog", "tools": catalog})
                counts = read_sessions(sessions, start.timestamp(), end.timestamp(), emit)
                process.stdin.close()
            except BrokenPipeError:
                print("Validator closed the replay stream before processing it", file=sys.stderr)
                return process.wait() or 1
            print(json.dumps(counts | window), flush=True)
            return process.wait() or int(counts["unreadable_sessions"] > 0)


if __name__ == "__main__":
    sys.exit(main())
