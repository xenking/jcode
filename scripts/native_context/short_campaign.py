"""Run the protocol-2 short Responses diagnostic in a private campaign.

Use the same --out directory as live.py so both commands consume the same
subscription claims. For a changed plan or build, use a fresh --out directory.
With the same --cases, --base-binary, --binary and --out, run:

    python3 scripts/native_context/live.py <inputs> --pilot
    python3 scripts/native_context/short_campaign.py <inputs> --prepare
    python3 scripts/native_context/short_campaign.py <inputs> --resume RUN_ID --subscription
    python3 scripts/native_context/short_campaign.py --out DIR --report RUN_ID --final

The pilot uses loopback. The subscription command spends real quota and runs
one new attempt by default. Use --max-attempts to set a larger serialized
batch of at most 30 attempts. Each attempt retains the five-response ceiling.
Use --report without --final to inspect coverage while work remains.
A started slot without a receipt is reported as incomplete and never retried.
P1 is unsupported on this route. The experiment measures diagnostic tasks.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform

import campaign
from cases import TYPES, materialize
from corpus import sha
import live
from runner import require, safe_output
from trials import ARMS, EFFORT, LIMIT, MODEL, PROTOCOL


SUBSCRIPTION_ROUTE = "https/sse"
PROVIDER = "openai"
SLOTS = 2 * len(TYPES) * len(ARMS)


def host_class():
    return f"{platform.system().lower()}-{platform.machine().lower()}"


def inputs(cases, base_binary, binary):
    data = cases.read_bytes()
    case_digest = hashlib.sha256(data).hexdigest()
    fixture = json.loads(data, object_pairs_hook=campaign.unique_object)
    tasks = fixture["tasks"]
    require(fixture["schema"] == 1 and type(fixture["seed"]) is int
            and tuple(task["kind"] for task in tasks) == TYPES
            and len({task["tree"] for task in tasks}) == len(TYPES), "invalid short diagnostic cases")
    for task in tasks:
        materialize(task)
    paths = {"A": base_binary.resolve(strict=True), "candidate": binary.resolve(strict=True)}
    builds = {arm: sha(path) for arm, path in paths.items()}
    slots = []
    for index, (key, task, arm) in enumerate(live.order(tasks)):
        build_key = "A" if arm == "A" else "candidate"
        build = builds[build_key]
        assignment = dict(dataset_id=case_digest, tree_alias=task["tree"], case=task["kind"],
                          task_type="synthetic_diagnostic", checkpoint=str(task["boundary"]),
                          split="dev", role="diagnostic", provider=PROVIDER, requested_model=MODEL,
                          actual_model=MODEL, effort=EFFORT, host_class=host_class(), arm=arm,
                          route=SUBSCRIPTION_ROUTE, lane="short-responses", evidence_mode="task_only",
                          repetition=int(key.split("-")[1]), seed=fixture["seed"],
                          budget=dict(max_model_responses=LIMIT), build=build, protocol_version=PROTOCOL)
        attempt_identity = live.identity(index, case_digest, build, arm, task, True)
        slots.append((assignment, key, attempt_identity, paths[build_key], task))
    return slots


def prepare(out, slots):
    return campaign.issue(out / "campaign", (assignment for assignment, *_ in slots))


def finish(run, assignment_id, identity, binary, result):
    observed_response = result.get("response_identity") or {}
    stop = result.get("stop")
    observed = dict(build=None if stop == "changed_binary" else sha(binary), requested_model=identity["model"],
                    actual_model=observed_response.get("actual_model"),
                    provider=observed_response.get("provider"), route=observed_response.get("transport"),
                    effort=identity["effort"], host_class=host_class(), protocol_version=identity["protocol"])
    status = "failed"
    if result["accepted"]:
        status = "accepted"
    elif stop == "timeout":
        status = "timeout"
    elif stop == "interrupted":
        status = "interrupted"
    metrics = {key: result.get(key) for key in (
        "elapsed_ns", "ttft_ns", "tool_errors", "retrieved_id", "completed", "observed_start_model")}
    metrics["completed_responses"] = result.get("calls")
    metrics["calls"] = result.get("calls") if result.get("completed") else None
    metrics.update(usage=result.get("usage", {}))
    metrics.update({f"fact_{key}": value for key, value in result.get("facts", {}).items()})
    run.finish(assignment_id, status=status, observed=observed, metrics=metrics)


def resume(out, run_id, slots, max_attempts):
    require(1 <= max_attempts <= SLOTS, "invalid subscription batch limit")
    run = campaign.open_campaign(out / "campaign", run_id)
    require(list(run.assignments.values()) == [assignment for assignment, *_ in slots],
            "short diagnostic inputs changed")
    live_dir = safe_output(out / "live")
    with live.series_lock(out, True):
        for assignment, key, identity, binary, task in slots:
            assignment_id = campaign.checksum(assignment)
            start, terminal = run.records(assignment_id)
            # The legacy slot is authoritative across both entry points. Claim
            # it before writing a campaign start or invoking the paid process.
            legacy_claim = live_dir / (key + ".started")
            require(start is None or legacy_claim.is_file(), "missing shared claim for started assignment")
            if not max_attempts and not legacy_claim.is_file():
                break
            receipt, fresh, result = live.receipts(live_dir, key, identity)
            if terminal is not None:
                require(not fresh and result is not None, "missing shared receipt for terminal assignment")
                continue
            if start is None:
                require(run.start(assignment_id), "campaign slot already claimed")
            if fresh:
                max_attempts -= 1
                result = live.record_trial(receipt, identity, binary, task, assignment["arm"], True)
            if result is None:
                print(json.dumps(dict(key=key, status="interrupted_do_not_repeat")), flush=True)
                continue
            finish(run, assignment_id, identity, binary, result)
            print(json.dumps(dict(key=key, accepted=result["accepted"], status=result.get("stop", "completed"),
                                  calls=result.get("calls"))), flush=True)
            if fresh and result.get("stop") in live.STOP_SERIES:
                break
    return run


def report(out, run_id, final):
    run = campaign.open_campaign(out / "campaign", run_id, verify_attempts=False)
    summary = run.report(final=final)
    summary["p1_status"] = "unsupported"
    return summary


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    action = parser.add_mutually_exclusive_group(required=True)
    action.add_argument("--prepare", action="store_true")
    action.add_argument("--resume", metavar="RUN_ID")
    action.add_argument("--report", metavar="RUN_ID")
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--cases", type=Path)
    parser.add_argument("--base-binary", type=Path)
    parser.add_argument("--binary", type=Path)
    parser.add_argument("--subscription", action="store_true")
    parser.add_argument("--max-attempts", type=int, default=1)
    parser.add_argument("--final", action="store_true")
    args = parser.parse_args()
    if args.subscription != bool(args.resume) or args.final and not args.report:
        parser.error("--resume requires --subscription. Use --final with --report.")
    if not args.report and not all((args.cases, args.base_binary, args.binary)):
        parser.error("--prepare and --resume require --cases, --base-binary and --binary")
    try:
        out = safe_output(args.out)
        if args.report:
            summary = report(out, args.report, args.final)
            print(json.dumps(summary, sort_keys=True))
            return int(args.final and not summary["complete"])
        slots = inputs(args.cases, args.base_binary, args.binary)
        if args.prepare:
            print(prepare(out, slots).run_id)
        else:
            resume(out, args.resume, slots, args.max_attempts)
        return 0
    except (OSError, ValueError, KeyError, TypeError, OverflowError):
        parser.exit(1, "short campaign: invalid inputs, mismatched identity, or invalid campaign state\n")


if __name__ == "__main__":
    raise SystemExit(main())
