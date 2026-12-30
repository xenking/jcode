#!/usr/bin/env python3
"""Run one warmup and five interleaved local native-context verification cycles."""

import argparse
from collections import defaultdict
import fcntl
import json
import os
from pathlib import Path
import signal
from statistics import median
import subprocess
import sys
import time

from corpus import dump, sha
from runner import MODES, require, safe_output
import wire

REPO = Path(__file__).resolve().parents[2]
VERIFY = REPO / ".jcode/skills/verify-jcode/scripts/verify-jcode"
PROVIDER = REPO / "scripts/fake_openai_server.py"
ARMS = tuple(MODES)
RESTART_METRICS = ("daemon_spawn_to_debug_ready_ms", "tmux_resume_to_ready_ms",
                   "worker_dm_to_ready_ms")
SIGNALS = (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)
WIRE_FILES = ("run.json", "cleanup.json", "native-context.json", "provider.jsonl")
OFF_WIRE = "native-context-normalized-wire.json"


def read(path):
    return json.loads(path.read_bytes())


def orders():
    yield ARMS
    for offset in range(1, 6):
        index = offset % len(ARMS)
        yield ARMS[index:] + ARMS[:index]


def publish(path, value):
    temp = path.with_name(f".{path.name}.{time.time_ns()}")
    dump(temp, value)
    os.link(temp, path)
    temp.unlink()


def cleaned(evidence):
    if not (evidence / "cleanup.json").is_file():
        return False
    proof = read(evidence / "cleanup.json")
    run = read(evidence / "run.json")
    return (proof["status"] == "cleaned" and proof["runtime_removed"]
            and proof["evidence"] == str(evidence) and run["evidence"] == str(evidence)
            and not Path(run["runtime"]).exists())


def recover(evidence, log, lock):
    if (evidence / "run.json").is_file() and not cleaned(evidence):
        with log.open("xb") as errors:
            subprocess.run([sys.executable, VERIFY, "cleanup", "--evidence", evidence],
                           stdout=errors, stderr=subprocess.STDOUT, start_new_session=True,
                           pass_fds=(lock,), check=True)
        require(cleaned(evidence), "Verifier did not prove runtime cleanup")


def execute(command, log, stop, lock):
    with log.open("xb") as output:
        child = subprocess.Popen(command, stdout=output, stderr=subprocess.STDOUT,
                                 start_new_session=True, pass_fds=(lock,))
        try:
            while not stop:
                try:
                    return child.wait(timeout=0.25)
                except subprocess.TimeoutExpired:
                    continue
        finally:
            if child.poll() is None:
                child.terminate()
                try:
                    child.wait(timeout=60)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait()
        return child.returncode


def validate(evidence, arm, identity, baseline):
    require(cleaned(evidence), "Missing clean runtime proof")
    summary = wire.wire_summary(evidence, arm)
    require(summary["binary"] == identity["builds"]["A" if arm == "A" else "candidate"]
            and summary["provider"] == identity["provider"], "Unexpected binary or provider")
    if arm == "A0":
        old = read(baseline / "native-context.json")
        proof = read(evidence / "native-context.json")
        require(cleaned(baseline) and proof["a0_old_session"] == old["session"]
                and read(evidence / OFF_WIRE) == read(baseline / OFF_WIRE),
                "A0 proof differs from the recorded A baseline")
    files = WIRE_FILES + ((OFF_WIRE,) if arm in ("A", "A0") else ())
    return {name: sha(evidence / name) for name in files}


def attempt(evidence, arm, binary, identity, baseline, stop, lock):
    intent = evidence.with_suffix(".intent.json")
    receipt = evidence.with_suffix(".result.json")
    expected = dict(arm=arm, baseline=str(baseline) if baseline else None)
    if intent.exists():
        saved = read(intent)
        require(all(saved[key] == value for key, value in expected.items()),
                "Attempt arm or A baseline changed")
        recover(evidence, evidence.with_suffix(f".cleanup-{time.time_ns()}.log"), lock)
        if not receipt.exists():
            publish(receipt, dict(status="interrupted", load_before=saved["load_before"]))
        result = read(receipt)
        if result["status"] == "passed":
            require(validate(evidence, arm, identity, baseline) == result["hashes"],
                    "Evidence changed after validation")
        return result

    command = [sys.executable, VERIFY, "native-context", "--variant", arm,
               "--binary", binary, "--evidence", evidence]
    if baseline:
        command += ["--baseline-evidence", baseline]
    expected["command"] = list(map(str, command))
    expected["load_before"] = os.getloadavg()
    publish(intent, expected)
    started = time.monotonic_ns()
    result = dict(status="failed", load_before=expected["load_before"])
    try:
        if arm == "A0" and baseline is None:
            result["error"] = "No cleaned A baseline is available"
        elif not stop:
            result["exit_code"] = execute(command, evidence.with_suffix(".log"), stop, lock)
            if not stop and result["exit_code"] == 0:
                result["hashes"] = validate(evidence, arm, identity, baseline)
                result["status"] = "passed"
    except (OSError, ValueError, KeyError, TypeError) as error:
        result["error"] = str(error)
    finally:
        if stop:
            result["status"] = "interrupted"
        result["load_after"] = os.getloadavg()
        result["elapsed_ms"] = (time.monotonic_ns() - started) / 1e6
        publish(receipt, result)
        recover(evidence, evidence.with_suffix(f".cleanup-{time.time_ns()}.log"), lock)
    return result


def measurements(summary, proof, result):
    metrics = {key: median(r[key] for r in proof["restarts"]) for key in RESTART_METRICS}
    metrics["fixture_launch_ms"] = summary["fixture_launch_ms"]
    metrics["attempt_elapsed_ms"] = result["elapsed_ms"]
    for phase in ("before", "after"):
        for minutes, load in zip((1, 5, 15), result[f"load_{phase}"]):
            metrics[f"load_{phase}_{minutes}m"] = load
    for op, stats in summary["durations_ms"].items():
        if stats["n"]:
            metrics[f"{op}_ms"] = stats["p50"]
    metrics["all_measured_bytes"] = summary["all_measured_bytes"]
    for role, fields in summary["measurements"].items():
        metrics.update({f"{role}_{key}": value for key, value in fields.items()
                        if key.endswith("_bytes")})
    metrics.update({f"fold_{key}": value for key, value in summary.get("fold", {}).items()
                    if key.endswith("_bytes")})
    if "a0_legacy_tmux_resume_to_ready_ms" in proof:
        metrics["a0_legacy_tmux_resume_to_ready_ms"] = proof["a0_legacy_tmux_resume_to_ready_ms"]
    return metrics


def distributions(samples):
    stats = {key: wire.distribution(values) for key, values in sorted(samples.items())}
    for key, values in samples.items():
        stats[key].pop("p50")
        stats[key]["median"] = median(values)
    return stats


def report(cycles):
    by_arm = {arm: defaultdict(list) for arm in ARMS}
    pairs = (("A", "A0"), ("A0", "B"), ("B", "C"), ("C", "D"),
             ("A", "B"), ("A", "C"), ("A", "D"))
    paired = {f"{before}->{after}": defaultdict(list) for before, after in pairs}
    for cycle in cycles[1:]:
        data = cycle.get("metrics", {})
        for arm, metrics in data.items():
            for key, value in metrics.items():
                by_arm[arm][key].append(value)
        for before, after in pairs:
            a, b = data.get(before, {}), data.get(after, {})
            for key in a.keys() & b.keys():
                paired[f"{before}->{after}"][key].append(b[key] - a[key])
    return dict(method=1, sample_unit="one validated journey per arm per measured cycle",
                within_journey="median of restart timings; wire p50 for tool operations",
                p95="nearest rank", paired_delta="after minus before within the same cycle",
                all_measured_bytes="whole journey; A0 includes the legacy migration",
                inclusion="all five arms must pass aggregate validation for a cycle to contribute",
                complete=len(cycles) == 6 and all("metrics" in cycle for cycle in cycles),
                cycles=cycles, distributions={k: distributions(v) for k, v in by_arm.items()},
                paired_deltas={k: distributions(v) for k, v in paired.items()})


def run(out, base, binary, stop):
    identity_file = out / "identity.json"
    here = Path(__file__).resolve().parent
    sources = [*(here / name for name in ("cycles.py", "corpus.py", "runner.py", "wire.py")),
               PROVIDER, VERIFY, *VERIFY.parent.glob("*.py")]
    identity = dict(method=1, builds={"A": sha(base), "candidate": sha(binary)},
                    provider=sha(PROVIDER), sources={str(p.relative_to(REPO)): sha(p) for p in sources})
    with (out / ".lock").open("ab") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if identity_file.exists():
            require(read(identity_file) == identity, "Run inputs changed; use a new output directory")
        else:
            publish(identity_file, identity)
        cycles = []
        last_a = None
        for index, order in enumerate(orders()):
            if stop:
                break
            directory = out / ("warmup" if index == 0 else f"cycle-{index}")
            directory.mkdir(exist_ok=True)
            cycle = dict(index=index, order=order, attempts={})
            cycles.append(cycle)
            for arm in order:
                if stop:
                    break
                evidence = directory / arm
                result = attempt(evidence, arm, base if arm == "A" else binary, identity,
                                 last_a if arm == "A0" else None, stop, lock.fileno())
                cycle["attempts"][arm] = result
                if arm == "A" and result["status"] == "passed":
                    last_a = evidence
            if len(cycle["attempts"]) == len(ARMS) and all(
                    a["status"] == "passed" for a in cycle["attempts"].values()):
                try:
                    combined = wire.aggregate(directory)
                    cycle["metrics"] = {
                        arm: measurements(combined["arms"][arm],
                                          read(directory / arm / "native-context.json"),
                                          cycle["attempts"][arm]) for arm in ARMS}
                except (OSError, ValueError, KeyError, TypeError) as error:
                    cycle["validation_error"] = str(error)
        result = report(cycles)
        target = out / ("summary.json" if result["complete"] else f"summary-{time.time_ns()}.json")
        if target.exists():
            require(read(target) == json.loads(json.dumps(result)), "Completed report changed")
        else:
            publish(target, result)
        print(target, flush=True)
        return 128 + stop[0] if stop else int(not result["complete"])


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-binary", type=Path, required=True)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    stop = []

    def terminate(sig, _frame):
        if not stop:
            stop.append(sig)

    for sig in SIGNALS:
        signal.signal(sig, terminate)
    try:
        base, binary = (p.resolve(strict=True) for p in (args.base_binary, args.binary))
        require(all(p.is_file() and os.access(p, os.X_OK) for p in (base, binary)),
                "Pass executable baseline and candidate binaries")
        return run(safe_output(args.out), base, binary, stop)
    except (ValueError, OSError, subprocess.SubprocessError) as error:
        print(f"cycles: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
