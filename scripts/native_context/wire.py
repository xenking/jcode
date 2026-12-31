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


def result(record, call):
    rows = [row["content"] for row in record["messages"]
            if row["role"] == "tool" and row.get("tool_call_id") == call]
    require(len(rows) <= 1, f"duplicate tool result: {call}")
    return re.sub(r"^\[tool timing: [^\]]*\][ \n]", "", rows[0]) if rows else None


def tool_input(record, call):
    calls = [tool["function"] for row in record["messages"] for tool in row.get("tool_calls", [])
             if tool["id"] == call]
    require(len(calls) == 1 and calls[0]["name"] == "context", f"missing context call: {call}")
    return json.loads(calls[0]["arguments"])


def fold_summary(records, proof):
    records = [record for record in records if record["agent"]]
    folds = proof.get("folds", [])
    require(len(folds) == 2 and [fold["suffix"] for fold in folds] == ["", "-second"]
            and len({fold["block"] for fold in folds}) == len({fold["source"] for fold in folds}) == 2
            and len({fold["seed"] for fold in folds}) == 2
            and all(fold["seed"] in range(7) for fold in folds), "two independent blocks required")

    def first(predicate):
        found = next((i for i, record in enumerate(records) if predicate(record)), None)
        require(found is not None, "missing expected fold wire record")
        return found

    def received(call):
        return first(lambda record: result(record, call) is not None)

    def stage(action):
        marker = f"[e2e:native-context:{action}]"
        return first(lambda record: any(row["role"] == "user" and marker in str(row["content"])
                                        for row in record["messages"]))

    warm = received("native_fold")
    seeds = {n: result(records[warm], f"native_seed_{n}") for n in range(9)}
    require(all(text and f"fixture_{n}_unit_101()" in text and len(text) > 4096
                for n, text in seeds.items()), "warm prefix missing canonical source bytes")

    hidden = set()
    applied = set()
    transitions = []
    first_restore = []
    previous_cold = -1
    for fold in folds:
        suffix = fold["suffix"]
        call = f"native_fold{suffix}"
        block = fold["block"]
        warm = received(call)
        cold = stage(f"applied{suffix}")
        finalized = received(f"native_applied{suffix}_status")
        before, after = records[warm], records[cold]
        receipt = result(before, call)
        args = tool_input(before, call)
        status_call = f"native_fold{suffix}_status"
        offers = json.loads(result(before, status_call) or "{}").get("candidates", [])
        require(previous_cold < warm < cold < finalized
                and receipt.startswith(f"Context fold {block} deferred.")
                and args["action"] == "fold" and args["summary"] == fold["summary"]
                and args["evidence"] == [fold["source"]]
                and any(offer["candidate"] == args["candidate"] and fold["source"] in offer["sources"]
                        for offer in offers), "fold did not connect candidate, evidence and deferred receipt")
        applied.add(block)
        blocks = json.loads(result(records[finalized], f"native_applied{suffix}_status"))["blocks"]
        require({item["id"] for item in blocks if item["applied"] is True} == applied
                and len(blocks) == len(applied)
                and result(after, call) == receipt and tool_input(after, call)["summary"] == fold["summary"],
                "applied block missing from the cold wire")
        for index in (warm, cold):
            record = records[index]
            require(record.get("wire_bytes", 0) > 0
                    and re.fullmatch("[0-9a-f]{64}", record.get("wire_sha256", "")),
                    "missing serialized fold request data")
        before_logical, after_logical = (len(packed(record["messages"])) for record in (before, after))
        require(before["wire_bytes"] > after["wire_bytes"] and before_logical > after_logical,
                "fold did not shorten logical messages and the serialized request")
        require(result(before, f"native_seed_{fold['seed']}") == seeds[fold["seed"]],
                "deferred fold changed the warm prefix")
        hidden.add(fold["seed"])
        transitions.append(dict(before_body_bytes=before["wire_bytes"], after_body_bytes=after["wire_bytes"],
                                before_message_bytes=before_logical, after_message_bytes=after_logical))
        previous_cold = cold

        previous_restore = finalized
        for phase in ("", "-again", "-last"):
            restore = f"native_restore{phase}{suffix}"
            index = received(restore)
            record = records[index]
            source = seeds[fold["seed"]]
            page = json.loads(result(record, restore))
            args = tool_input(record, restore)
            require(index > previous_restore and args["action"] == "restore" and args["source"] == block
                    and page["source"] == fold["source"] and page["sources"] == [fold["source"]]
                    and page["offset"] == 0 and page["next"] == 4096
                    and page["bytes"] == len(source.encode()) and page["text"] == source[:4096],
                    "restore did not return exact bytes from its selected block")
            previous_restore = index
            if not phase:
                first_restore.append(index)

    overlap = received("native_fold-overlap")
    overlap_record = records[overlap]
    refusal = result(overlap_record, "native_fold-overlap")
    require(first_restore[0] < overlap < received("native_fold-second")
            and tool_input(overlap_record, "native_fold-overlap")["candidate"] ==
            tool_input(overlap_record, "native_fold")["candidate"]
            and ("fold range already acknowledged" in refusal or "unknown or stale fold candidate" in refusal),
            "stale or overlapping candidate was not rejected")
    worker = records[received("native_worker_restore")]
    foreign = records[received("native_foreign-source")]
    worker_source = json.loads(result(worker, "native_worker_restore"))["source"]
    require(tool_input(foreign, "native_foreign-source")["source"] == worker_source
            and "stale or inaccessible source" in result(foreign, "native_foreign-source"),
            "foreign source was not rejected")

    thresholds = {fold["seed"]: stage(f"applied{fold['suffix']}") for fold in folds}
    effective = 0
    warm_start = received("native_fold")
    for index, record in enumerate(records):
        if index < warm_start:
            continue
        message_bytes = packed(record["messages"])
        if result(record, "native_fold") is None and b"[e2e:native-context:seed:0]" not in message_bytes:
            continue
        require(result(record, "native_fold") is not None, "coordinator request lost the first fold receipt")
        effective += int(index >= min(thresholds.values()))
        for n, original in seeds.items():
            visible = index < thresholds.get(n, len(records))
            copies = message_bytes.count(f"fixture_{n}_unit_101()".encode())
            require(result(record, f"native_seed_{n}") == (original if visible else None)
                    and copies == int(visible), "wire source is absent, re-expanded or duplicated")

    return dict(**transitions[0], groups_removed=len(hidden), effective_requests=effective,
                independent_blocks=transitions, overlap_rejected=True, foreign_source_rejected=True)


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
                    else "status" if call.endswith("_status") else "fold" if call in {"native_fold", "native_fold-second"}
                    else "other")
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
        m["fold"] = fold_summary(records, proof)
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
