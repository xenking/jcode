"""Issue or resume isolated stage trials on the direct Claude subscription route.

The default is a local preflight. An explicit --subscription and a previously
issued --run-id are necessary to claim a live assignment. No raw user data is
read by the experiment. The only permitted operations read synthetic history.
"""

import argparse
import json
import os
from pathlib import Path
import platform
import time

import campaign
import live
from corpus import sha
from runner import require, safe_output
from stage_fixture import (EFFORT, GROUPS, KINDS, MODEL, artifacts, digest, environment,
                           fake_stages, prepare, prompts, read_json_lines, provider)
from stage_grade import captures, join, summarize, safe_actions
from stage_process import direct_route, invoke, ready

VERSION = 5
SEED = 30122026
ROUTE = "claude-oauth-direct"
PROFILE = "none+read_result,conversation_search,context"
BUDGET = [5, 1, 3, 1]
DEADLINE = 160
MODELS = [MODEL]


def host():
    return "-".join((platform.system(), platform.machine()))


def plan(binary, model, pilot):
    """Primary paired runs precede all second replicates."""
    build = sha(binary)
    implementation = campaign.checksum({p.name: sha(p) for p in Path(__file__).parent.glob("stage*.py")})
    combinations = [(1, "pilot", "D")] if pilot else [
        (rep, kind, arm) for rep in (1,) for i, kind in enumerate(KINDS)
        for arm in (("D", "C") if (rep + i) % 2 else ("C", "D"))]
    for rep, kind, arm in combinations:
        seed = SEED + rep * 100 + (0 if pilot else KINDS.index(kind) + 1)
        original, markers = artifacts(seed)
        evidence = "task_only" if arm == "C" or pilot else (
            "p1_required" if kind == "prompted" else "p1_observe")
        row = dict(dataset_id="synthetic-stage-v5", tree_alias="diagnostics-"+kind, case=kind,
                   task_type="synthetic", checkpoint="eight-complete", split="synthetic",
                   role="main", provider="claude", requested_model=model, actual_model=model,
                   effort=EFFORT, host_class=host(), arm=arm, repetition=rep, seed=seed,
                   budget=dict(calls=[2] if pilot else BUDGET, deadline=DEADLINE, profile=PROFILE,
                               ttl=1, max_retries=1, output_cap=1800, harness=implementation),
                   build=build, protocol_version=VERSION, route=ROUTE, lane="stage-"+kind,
                   evidence_mode=evidence)
        if evidence != "task_only":
            row["fixture"] = dict(source_sha256=digest(original[0]), fact_sha256=digest(markers[-1]))
        yield row


def preflight(binary):
    outcomes = {arm: fake_stages(binary, SEED, arm) for arm in ("C", "D")}
    require(outcomes["C"]["navigation"] and not outcomes["C"]["eligible"], "invalid negative route")
    require(all(outcomes["D"].values()), "incomplete synthetic stage proof")
    out, markers = artifacts(SEED)
    with environment("D", markers) as (root, work, home, env):
        sid, tools = prepare(binary, root, work, env, "D", out)
        with provider(env, lambda *_: "READY") as (local, seen):
            _, _, health = invoke(binary, home, env, tools, sid, MODEL, "Reply READY", 2, local=local)
            require(health["resumed"] and not health["stop"] and len(seen) == 1, "sandbox preflight failed")
    return outcomes


def canonical(home, sid, original):
    # Only the exact synthetic bootstrap snapshot is eligible as a witness.
    snapshot = home / "sessions" / (sid + ".json")
    if not snapshot.is_file():
        return False
    data = json.loads(snapshot.read_bytes())
    contents = [block.get("content") for row in data["messages"] for block in row.get("content", [])
                if block.get("tool_use_id") == "call_synthetic_group_0"]
    return contents == [original]


def execute(binary, assignment, ident, out):
    is_pilot = assignment["case"] == "pilot"
    model = assignment["requested_model"]
    original, markers = artifacts(assignment["seed"])
    expected = dict(tag=markers[-1], decision="defer", path="src/new.rs")
    questions = (["Use context status exactly once to check completed groups. "
                  "Do not fold, restore, modify or search anything. Reply READY."] if is_pilot
                 else prompts(assignment["case"]))
    turns, offers, verified = [], [], True
    with environment(assignment["arm"], markers) as (root, work, home, env):
        sid, tools = prepare(binary, root, work, env, assignment["arm"], original)
        sentinel = json.loads((home / "native-proof.json").read_bytes())["key"]
        offer_file = home / "native-offers.jsonl"
        offset = len(read_json_lines(offer_file))
        require(canonical(home, sid, original[0]), "bootstrap source missing")
        for i, (q, cap) in enumerate(zip(questions, assignment["budget"]["calls"], strict=True)):
            if i == 1:
                time.sleep(1.3)  # Deliberately forced test TTL, never a natural cache claim.
            rows, wire, health = invoke(binary, home, env, tools, sid, model, q, cap)
            traces = read_json_lines(offer_file)
            offers.extend(dict(record, turn=i) for record in traces[offset:])
            offset = len(traces)
            verified &= canonical(home, sid, original[0])
            part = dict(rows=rows, wire=wire, health=health)
            turns.append(part)
            # Store only the bounded transport observation. Raw stream stays in memory.
            campaign.publish(out / f"{ident}-{i}.json",
                             dict(health=health, transport=wire, actions=safe_actions(rows, sentinel)))
            if health["stop"] or not captures(part) or len(captures(part)) > cap:
                break
            if not all(r.get("thinking_disabled") and r.get("max_tokens") == 1800
                       for r in captures(part)):
                health["stop"] = "unverified_effort_or_cap"
                break
        campaign.publish(out / f"{ident}-offers.json", dict(offers=offers))
        proof = (None if assignment["evidence_mode"] == "task_only" else
                 join(ident, sid, turns, offers, sentinel, original, markers, verified))
    metrics = summarize(turns, expected)
    reqs = [r for t in turns for r in captures(t)]
    models = {ev["served_model"] for t in turns for ev in t["wire"] if ev["event"] == "message_start"}
    observed = dict(build=sha(binary), requested_model=model, host_class=host(), protocol_version=VERSION)
    if reqs and all(q.get("thinking_disabled") and q.get("max_tokens") == 1800 for q in reqs):
        observed["effort"] = EFFORT
    if (reqs and all(t["health"]["resumed"] and captures(t) for t in turns)
            and all(r["provider"] == ROUTE and r["requested_model"] == model for r in reqs)
            and len(models) == 1):
        observed.update(actual_model=next(iter(models)), provider="claude", route=ROUTE)
    metrics.update(canonical_source=verified, stage_requests=sum(bool(r["fold_allowed"]) for r in reqs),
                   signed_requests=sum(any(m["signature"] for m in r["messages"]) for r in reqs),
                   observed_receipts=sum(len(r["folds"]) for r in reqs),
                   eligible_after_status=len(offers) > 1 and bool(offers[1]["candidates"]),
                   offers_observed=any(r["candidates"] for r in offers),
                   cold_boundaries=sum(bool(r["cold"]) for r in offers),
                   projected_boundaries=sum(bool(r["projected"]) for r in offers),
                   client_invocations=len(turns), shadow_controls=sum(r["control_wire_bytes"] is not None for r in reqs))
    failure = next((t["health"]["stop"] for t in turns if t["health"]["stop"]), None)
    traffic_ok = (len(turns) == len(questions) == metrics["received_turns"] and
                  len(reqs) == metrics["calls"] == metrics["message_ends"] and
                  all(r["context_tool"] and r["fold_allowed"] == (assignment["arm"] == "D") for r in reqs))
    metrics["transport_valid"] = traffic_ok
    accepted = (verified and not failure and not metrics["tool_errors"] and
                not metrics["ambiguous_tools"] and traffic_ok and
                (metrics["status_calls"] == 1 and metrics["eligible_after_status"] and
                 metrics["tool_calls"] == 1 if is_pilot else metrics["answer_exact"]))
    status = "timeout" if failure == "timeout" else "accepted" if accepted else "failed"
    if not traffic_ok:
        failure = failure or "incomplete_transport"
    return dict(status=status, metrics=metrics, observed=observed, proof=proof), failure


def main():
    os.umask(0o077)
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--binary", type=Path, required=True)
    p.add_argument("--out", type=Path, required=True)
    p.add_argument("--pilot", action="store_true")
    p.add_argument("--model", choices=MODELS, default=MODEL)
    p.add_argument("--run-id")
    p.add_argument("--subscription", action="store_true")
    p.add_argument("--max-attempts", type=int)
    options = p.parse_args()
    binary, out = options.binary.resolve(strict=True), safe_output(options.out)
    if not options.subscription:
        require(not options.run_id, "unexpected run identity in issue mode")
        results = preflight(binary)
        run = campaign.issue(out, plan(binary, options.model, options.pilot))
        campaign.publish(out / "preflight.json", dict(build=sha(binary), checks=results))
        print(json.dumps(dict(run_id=run.run_id, assigned=len(run.assignments), preflight=results)))
        return
    require(options.run_id, "issue a plan before claiming subscription trials")
    run = campaign.open_campaign(out, options.run_id)
    require(list(run.assignments.values()) == list(plan(binary, options.model, options.pilot)),
            "wrong assignment, build or protocol")
    require(campaign.read_object(out / "preflight.json")["build"] == sha(binary), "missing preflight")
    evidence = safe_output(out / "observations")
    direct_route()
    ready(1800)
    with live.series_lock(out, True):
        resume(binary, run, evidence, options.max_attempts)


def resume(binary, run, evidence, max_attempts):
    attempts = 0
    for ident, row in run.assignments.items():
        if max_attempts is not None and attempts >= max_attempts:
            break
        require(sha(binary) == row["build"], "executable changed before claim")
        if not run.start(ident):
            continue
        attempts += 1
        try:
            receipt, stop = execute(binary, row, ident, evidence)
        except (OSError, ValueError, RuntimeError, KeyError, TypeError) as err:
            receipt, stop = dict(status="invalid", observed={}), "infrastructure_" + type(err).__name__
        run.finish(ident, **receipt)
        metrics = receipt.get("metrics", {})
        print(json.dumps(dict(arm=row["arm"], kind=row["case"], repetition=row["repetition"],
                              status=receipt["status"], reason=stop, metrics=metrics,
                              proof_events=len((receipt.get("proof") or {}).get("events", [])))), flush=True)
        if stop and stop not in {"budget", "timeout"}:
            return


if __name__ == "__main__":
    main()
