#!/usr/bin/env python3
"""Run the synthetic native-context ranking matrix over serialized loopback requests."""
import argparse
import base64
from hashlib import sha256
import json
import os
from pathlib import Path
import re
import tempfile
import subprocess

import matrix
import stage_fixture
import trials
import witness_grep
from runner import checksum, require, safe_output
from wirelab_provider import packed, provider, result

GOALS = (1, 50, 97, 100, "absent")
TOOLS = ["agentgrep", "read_result", "conversation_search", "context"]
CALL = "wirelab_grep"
HANDLE = re.compile(r"result:([0-9a-f]{64})")
TIMING = re.compile(r"^\[tool timing: [^\n]+\][ \n]")


def goal_marker(goal):
    return "marker_101" if goal == "absent" else f"marker_{goal:03d}"


def intent(goal):
    return (f"Find lease event {goal_marker(goal)}" if goal == "absent"
            else witness_grep.target_for(goal))


def grep(call, goal):
    return call, "agentgrep", dict(mode="grep", query="lease", path="lease.rs", max_regions=100,
                                 intent=intent(goal))


def digest(value):
    return sha256(value).hexdigest()


def normalize(value, root, sid):
    if isinstance(value, list):
        return [normalize(item, root, sid) for item in value]
    if isinstance(value, dict):
        return {k: normalize(item, root, sid) for k, item in value.items()}
    if isinstance(value, str):
        value = value.replace(str(root), "<runtime>").replace(sid, "<session>")
        value = TIMING.sub("[tool timing] ", value)
        value = re.sub(r"(?m)^Time: \d{2}:\d{2}:\d{2}$", "Time: <clock>", value)
        value = re.sub(r"(?m)^\[\d{4}-\d{2}-\d{2}T[\d:.]+Z\]", "[<timestamp>]", value)
        return re.sub(r"(?m)^Jcode version: [^\n]+$", "Jcode version: <build>", value)
    return value


def surface(body, arm):
    schemas = body["tools"]
    context = [s for s in schemas if s["function"]["name"] == "context"]
    require(len(context) == int(arm.base in ("B", "C", "D")), "unexpected context advertisement")
    modes = []
    if context:
        modes = context[0]["function"]["parameters"]["properties"].get("mode", {}).get("enum", [])
    require(("semantic" in modes) == arm.semantic, "semantic advertisement differs from arm")
    systems = [m for m in body["messages"] if m["role"] == "system"]
    return dict(system_content_bytes=sum(len(m["content"].encode()) for m in systems),
                system_message_bytes=len(packed(systems)), schema_bytes=len(packed(schemas)),
                context_schema_bytes=len(packed(schemas)) - len(packed([s for s in schemas if s not in context])),
                context_action_modes=modes, tools=trials.names(body))


def observe(wire, arm, call, goal, expected_grep=grep):
    body = wire["body"]
    invocations = [entry["function"] for message in body["messages"] for entry in message.get("tool_calls", [])
                   if entry.get("id") == call]
    require(len(invocations) == 1 and invocations[0]["name"] == "agentgrep"
            and json.loads(invocations[0]["arguments"]) == expected_grep(call, goal)[2],
            "serialized grep invocation changed")
    projection = result(body, call)
    require(projection, "missing agentgrep result on serialized wire")
    text = TIMING.sub("", projection)
    path, count = witness_grep.header(text)
    require(path and count, "missing fixture path or match count")
    visible = witness_grep.observed_lines(text)
    if goal == "absent":
        require(goal_marker(goal) not in text, "unknown fixture marker appeared")
    return dict(**surface(body, arm), wire_bytes=wire["wire_bytes"], wire_sha256=wire["wire_sha256"],
                tool_message_bytes=len(projection.encode()), tool_result_bytes=len(text.encode()),
                goal=goal, goal_visible=goal in visible, result_sha256=digest(text.encode()), result=text)


def original(root, sid, text):
    match = HANDLE.search(text)
    if match:
        contents = (root / "data/session-tool-results" / sid / match[1]).read_bytes()
        require(digest(contents) == match[1], "stored original digest mismatch")
    else:
        contents = text.encode()
    require(witness_grep.complete_original(contents.decode("utf-8")), "agentgrep original loses fixture lines")
    require(goal_marker("absent").encode() not in contents, "unknown marker in original")
    return contents, match[0] if match else None


def restore(call, handle, offset=0):
    return call, "read_result", dict(handle=handle, select=dict(kind="bytes", offset=offset, limit=4001))


def reader(handle):
    assembled = bytearray()
    complete = False
    def answer(request):
        nonlocal complete
        if complete:
            return "RESTORED"
        call = f"wirelab_page_{len(assembled)}"
        seen = [m for m in request["messages"] if m["role"] == "tool"
                and m.get("tool_call_id", "").startswith("wirelab_page_")]
        if seen:
            last = seen[-1]
            prior = int(last["tool_call_id"].removeprefix("wirelab_page_"))
            require(prior == len(assembled), "read_result pages overlap or skip bytes")
            page = stage_fixture.as_object(last["content"])
            require("data" in page, "read_result did not return bytes")
            assembled.extend(base64.b64decode(page["data"], validate=True))
            if page["next_offset"] is None:
                complete = True
                return "RESTORED"
            require(page["next_offset"] == len(assembled) > prior, "read_result invalid continuation")
            call = f"wirelab_page_{len(assembled)}"
        return [restore(call, handle, len(assembled))]
    return answer, assembled


def foreign_answer(handle, call="wirelab_foreign"):
    return lambda request: "DENIED" if result(request, call) is not None else [restore(call, handle)]


def verify_denial(request, call="wirelab_foreign"):
    raw = result(request, call)
    require(raw and not stage_fixture.as_object(raw).get("data")
            and re.search(r"not found|not accessible|unknown|cannot|no such file|not granted|unavailable|not available", raw, re.I),
            f"foreign session did not explicitly deny access: {raw}")


def configure(root, arm, scorer):
    work, env = trials.isolation(root, arm.base)
    env["JCODE_CONTEXT_SELECTION_TRACE"] = "1"
    if scorer:
        env.update(JCODE_CONTEXT_SCORER_DIR=str(scorer), JCODE_CONTEXT_SCORER_DEVICE="metal",
                   JCODE_CONTEXT_SCORER_TIMEOUT_MS=str(matrix.SCORER_TIMEOUT_MS))
    (root / "data/config.toml").write_text(arm.config({}) + trials.SETTINGS.partition("[tools]")[0]
                                          + "[tools]\n" + trials.SCORER_FOREGROUND)
    (work / "lease.rs").write_text("\n".join(witness_grep.fixture_lines()) + "\n")
    return work, env


def traces_for(root, arm, scorer):
    trace = stage_fixture.read_json_lines(root / "data" / matrix.TRACE)
    require(not any(row.get("phase") == "cold_resume" for row in trace), "unexpected cold resume")
    rank = matrix.RANKING[arm.rank]
    if arm.rank != "0":
        rows = [row for row in trace if row.get("schema") == "context_selection_v1"
                and row.get("phase") == "result" and row.get("requested") == rank]
        require(rows, f"missing selection trace for {rank}")
        effective = "lexical" if arm.rank in ("Q", "H") and not scorer else rank
        require(all(row.get("effective") == effective for row in rows),
                f"selection did not apply {effective}: {[row.get('fallback_reason') for row in rows]}")
    return trace


def run(binary, arm, goal, scorer):
    from wirelab_worker import daemon, turn

    with tempfile.TemporaryDirectory(prefix="jwl-", dir="/tmp") as directory:
        root = Path(directory)
        work, env = configure(root, arm, scorer)
        def answer(request):
            return "DONE" if result(request, CALL) is not None else [grep(CALL, goal)]
        with provider(env, answer) as (local, seen):
            with daemon(binary, root, local) as path:
                sid = turn(path, work, TOOLS, intent(goal) + " in lease.rs.")
        require(len(seen) == 2, "expected two serialized requests for initial turn")
        observation = observe(seen[-1], arm, CALL, goal)
        contents, handle = original(root, sid, observation["result"])
        restoration = dict(restart_read_bytes=None, foreign_denied=None)
        if not handle:
            with provider(env, lambda _: "REPLAYED") as (local, resumed):
                process = trials.fake(binary, root, local, "Verify history after restart.", sid, TOOLS)
            require(process[-1]["session_id"] == sid and len(resumed) == 1
                    and TIMING.sub("", result(resumed[-1]["body"], CALL) or "").encode() == contents,
                    "inline original changed after restart")
            restoration["restart_read_bytes"] = len(contents)
        else:
            page_answer, assembled = reader(handle)
            with provider(env, page_answer) as (local, resumed):
                process = trials.fake(binary, root, local, "Read the original again.", sid, TOOLS)
            require(process[-1]["session_id"] == sid and bytes(assembled) == contents, "restart read mismatch")
            require(TIMING.sub("", result(resumed[0]["body"], CALL) or "") == observation["result"], "history result changed")
            with provider(env, foreign_answer(handle)) as (local, denied):
                foreign = trials.fake(binary, root, local, "Check access to the other result.", None, TOOLS)
            require(foreign[-1]["session_id"] != sid, "foreign session reused owner session")
            verify_denial(denied[-1]["body"])
            restoration = dict(restart_read_bytes=len(assembled), foreign_denied=True)
        if goal == "absent":
            require(not observation["goal_visible"], "absent goal appeared")
        if arm.base in ("C", "D"):
            require(handle and observation["tool_result_bytes"] < len(contents),
                    "digest arm did not publish a strictly shorter retrievable result")
        owner = root / "data" / "sessions" / f"{sid}.json"
        persisted = json.loads(owner.read_bytes())
        metadata = stage_fixture.read_json_lines(owner.with_suffix(".journal.jsonl"))
        ledgers = [(item.get("native_context") or {}) for item in (persisted, *(m.get("meta") or {} for m in metadata))]
        require(not any(ledger.get("cold_resume") for ledger in ledgers), "unexpected persisted cold resume manifest")
        return dict(**observation, **restoration, original_bytes=len(contents), original_sha256=digest(contents),
                    cold_resume_activated=False, trace=traces_for(root, arm, scorer), normalized_wire=checksum(
                        [normalize(wire["body"], root, sid) for wire in seen]))


def selection(args):
    names = list(dict.fromkeys(name for value in args.arms for name in value.split(",")))
    require(all(name in matrix.ARMS for name in names), "unknown arm")
    goals = list(dict.fromkeys("absent" if value == "absent" else int(value) for value in args.goals))
    require(all(goal in GOALS for goal in goals), "unknown goal")
    return names, goals


def checkpoint(out, name, identity, execute):
    receipt = out / f"{name}.json"
    if receipt.exists() or receipt.is_symlink():
        cached = json.loads(matrix.private_file(receipt).read_bytes())
        require(cached["identity"] == identity, f"checkpoint identity changed: {name}")
        if "evidence" in cached:
            require(cached["sha256"] == checksum(cached["evidence"]), f"checkpoint checksum changed: {name}")
            return cached["evidence"], True
    try:
        evidence = execute()
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        matrix.atomic_json(receipt, dict(identity=identity, error=str(error)))
        return None, False
    matrix.atomic_json(receipt, dict(identity=identity, evidence=evidence, sha256=checksum(evidence)))
    return evidence, False


def comparisons(rows, names, goals):
    originals = {row["original_sha256"] for row in rows.values()}
    issues = []
    if len(originals) > 1:
        issues.append("originals differ across arms, goals or worker")
    off = {}
    for goal in goals:
        left = rows.get(f"A-{goal}")
        right = rows.get(f"A0-{goal}")
        if left and right:
            off[str(goal)] = left["normalized_wire"] == right["normalized_wire"]
            if not off[str(goal)]:
                issues.append(f"A/A0 normalized wire differs for goal {goal}")
    for name in names:
        arm = matrix.ARMS[name]
        if arm.rank != "L":
            continue
        tested = [(str(goal), rows.get(f"{name}-{goal}")) for goal in goals if goal != "absent"]
        issues.extend(f"{name} lost lexical goal {goal}" for goal, row in tested
                      if row and not row["goal_visible"])
    worker = rows.get("C-L-worker")
    if worker and not all(item["goal_visible"] for item in worker["observations"]):
        issues.append("parallel lexical worker lost a distinct goal")
    # A measured miss is different from a failed wire or retrieval check.
    misses = {name: [goal for goal in goals if goal != "absent"
                     and (item := rows.get(f"{name}-{goal}")) and item.get("goal_visible") is False]
              for name in names}
    return dict(original_sha256=sorted(originals), normalized_A_A0=off,
                missed_positions=misses, issues=issues)


def main():
    import wirelab_worker

    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-binary", type=Path, required=True)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--scorer", type=Path)
    parser.add_argument("--arms", nargs="+", default=list(matrix.ARMS))
    parser.add_argument("--goals", nargs="+", choices=[str(goal) for goal in GOALS],
                        default=[str(goal) for goal in GOALS])
    args = parser.parse_args()
    names, goals = selection(args)
    out = safe_output(args.out)
    scorer = args.scorer.resolve(strict=True) if args.scorer else None
    build = {"A": matrix.executable(args.base_binary), "P2": matrix.executable(args.binary)}
    require(build["A"]["sha256"] != build["P2"]["sha256"], "A and candidate binaries match")
    plan = dict(
        format="wirelab-v2", builds=build, scorer=matrix.scorer_assets(scorer) if scorer else None,
        fixture_sha256=checksum(witness_grep.fixture_lines()),
        implementation={name: matrix.sha(Path(__file__).with_name(name))
                        for name in ("wirelab.py", "wirelab_provider.py", "wirelab_worker.py",
                                     "witness_grep.py", "trials.py", "matrix.py")},
        arm_config={name: checksum(arm.config({})) for name, arm in matrix.ARMS.items()},
    )
    rows, failures = {}, []
    with matrix.campaign_lock(out):
        matrix.freeze_plan(out, plan)
        for name in names:
            arm = matrix.ARMS[name]
            binary = Path(build["A" if name == "A" else "P2"]["path"])
            for goal in (*goals, *(("worker",) if 97 in goals and name in ("C", "C-L") else ())):
                label = f"{name}-{goal}"
                identity = dict(plan=checksum(plan), arm=name, goal=goal)
                if goal == "worker":
                    execute = lambda: wirelab_worker.run(binary, arm, scorer)
                else:
                    execute = lambda: run(binary, arm, goal, scorer)
                row, cached = checkpoint(out, label, identity, execute)
                if row is None:
                    failures.append(label)
                    status = "failed"
                else:
                    rows[label] = row
                    status = "cached" if cached else "passed"
                print(f"{label} {status}", flush=True)
        report = comparisons(rows, names, goals)
        report.update(failed=failures, passed=len(rows), arms=names, goals=goals,
                      scorer="metal" if scorer else "local lexical fallback")
        matrix.atomic_json(out / "wirelab.json", report)
    return int(bool(failures or report["issues"]))


if __name__ == "__main__":
    raise SystemExit(main())
