#!/usr/bin/env python3
"""Verify and aggregate native-context fake-daemon requests without exporting message contents."""

import argparse
from collections import Counter, defaultdict
import hashlib
import json
import math
import os
from pathlib import Path
import re

from corpus import dump
from runner import MODES, require, safe_output


def packed(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode()


def distribution(values):
    if not values:
        return {"n": 0}
    seq = sorted(values)
    return dict(n=len(seq), minimum=seq[0], maximum=seq[-1],
                p50=seq[math.ceil(len(seq) * 0.5) - 1], p95=seq[math.ceil(len(seq) * 0.95) - 1])


def wire_summary(root, arm):
    run = json.loads((root / "run.json").read_bytes())
    proof = json.loads((root / "native-context.json").read_bytes())
    cleanup = json.loads((root / "cleanup.json").read_bytes())
    require(proof["status"] == "passed" and proof["variant"] == arm and len(proof["restarts"]) == 2
            and cleanup["status"] == "cleaned" and cleanup["runtime_removed"], "incomplete daemon proof")
    if arm in ("B", "C", "D"):
        lookup = proof["worker_lookup"]
        require(lookup["own"] == 1 and lookup["parent"] == 0 and lookup["restored_bytes"] > 0,
                "missing isolated worker navigation")
    records = [json.loads(line) for line in (root / "provider.jsonl").read_bytes().splitlines()]
    m = dict(binary=run["binary_sha256"], provider=run["provider_sha256"], variant=arm,
             fixture_launch_ms=proof["fixture_launch_to_ready_ms"], cleanup=True,
             requests=len(records), measured_agent_bodies=sum(bool(r["agent"] and r.get("wire_bytes")) for r in records),
             all_measured_bytes=sum(r.get("wire_bytes", 0) for r in records),
             a0_equal=proof.get("a0_wire_equal"), worker_lookup=proof.get("worker_lookup"), measurements={})
    for key in ("daemon_spawn_to_debug_ready_ms", "tmux_resume_to_ready_ms", "worker_dm_to_ready_ms"):
        m[key] = distribution([r[key] for r in proof["restarts"]])
    receipts = {}
    times = defaultdict(list)
    for record in records:
        if not record["agent"]:
            continue
        for row in record["messages"]:
            call = row.get("tool_call_id", "")
            if not call.startswith("native_") or row["role"] != "tool":
                continue
            match = re.match(r"^\[tool timing: [^\]]*duration=(\d+)ms\][ \n]", row["content"])
            role = "worker" if call.startswith("native_worker") else "root"
            key = (role, call)
            if key in receipts:
                continue
            receipts[key] = True
            if match:
                op = "read_result" if re.search(r"_(?:root|worker)-(?:original|again|last)_", call) else (
                    "restore" if call.startswith("native_restore") or call == "native_worker_restore"
                    else "search" if call in {"native_search", "native_worker_search", "native_worker_parent"}
                    else "status" if call.endswith("_status") else "fold" if call == "native_fold" else "other")
                times[op].append(int(match[1]))
            if call != f"native_{role}-build":
                continue
            require(match and record.get("wire_bytes") and
                    re.fullmatch("[0-9a-f]{64}", record["wire_sha256"]), "missing serialized request data")
            tools = record["tools"]
            context = [t for t in tools if t["function"]["name"] == "context"]
            payload = row["content"][match.end():].encode()
            digest = payload.startswith(b"Context digest (")
            require(len(context) == int(arm not in ("A", "A0")) and digest == (arm in ("C", "D")),
                    "incorrect observed mode")
            source_hash = proof.get(f"{role}_original_sha256") if digest else hashlib.sha256(payload).hexdigest()
            require(source_hash and (not digest or source_hash.encode() in payload), "invalid source fingerprint")
            all_messages = record["messages"]
            m["measurements"][role] = dict(
                tool_bytes=len(payload), original_sha256=source_hash, digest=digest,
                http_body_bytes=record["wire_bytes"], logical_messages_bytes=len(packed(all_messages)),
                system_bytes=sum(len(packed(msg)) for msg in all_messages if msg["role"] == "system"),
                tool_schema_bytes=len(packed(tools)), context_schema_bytes=len(packed(tools)) -
                len(packed([t for t in tools if t not in context])), schema_count=len(tools),
            )
    require(set(m["measurements"]) == {"root", "worker"}, "both tool profiles required")
    m["durations_ms"] = {key: distribution(samples) for key, samples in times.items()}
    if arm == "D":
        fold = proof["fold"]
        folded = None
        previous = None
        for r in records:
            if not r["agent"]:
                continue
            seen = {msg.get("tool_call_id") for msg in r["messages"] if msg["role"] == "tool"}
            if "native_fold" not in seen:
                continue
            seeds = {key for key in seen if key and re.fullmatch(r"native_seed_\d+", key)}
            if folded is None and len(seeds) == 9:
                previous = (r, seeds)
                continue
            if folded is None:
                require(previous and seeds < previous[1], "no deferred/applied transition on the wire")
                before = previous[0]
                folded = previous[1] - seeds
                m["fold"] = dict(groups_removed=len(folded), before_body_bytes=before["wire_bytes"],
                                 after_body_bytes=r["wire_bytes"], effective_requests=0,
                                 before_message_bytes=fold["wire_bytes_before"],
                                 after_message_bytes=fold["wire_bytes_after"])
                require(before["wire_bytes"] > r["wire_bytes"], "fold did not shorten the full request")
            require(not (folded & seeds), "a restored or reloaded request expanded an applied block")
            m["fold"]["effective_requests"] += 1
        require(folded and m["durations_ms"]["restore"]["n"] >= 3, "missing restore/restart proof")
    return m


def aggregate(directory):
    data = {arm: wire_summary(directory / arm, arm) for arm in MODES}
    require(data["A0"]["a0_equal"] == data["A"]["requests"], "off-mode compatibility incomplete")
    require(len({v["provider"] for v in data.values()}) == 1, "provider fixture changed")
    require(len({data[a]["binary"] for a in ("A0","B","C","D")}) == 1, "mixed builds")
    for role in ("root", "worker"):
        checksums = Counter(row["measurements"][role]["original_sha256"] for row in data.values())
        require(len(checksums) == 1, "input or artifact differs across modes")
    return dict(method=1, arms=data)


if __name__ == "__main__":
    os.umask(0o077)
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--runs", type=Path, required=True)
    p.add_argument("--out", type=Path, required=True)
    args = p.parse_args()
    directory = safe_output(args.out)
    dump(directory / "wire.json", aggregate(args.runs))
