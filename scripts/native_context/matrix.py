#!/usr/bin/env python3
"""Freeze, execute, and report a private v9 offline native-context matrix."""

import argparse
from collections import Counter, defaultdict
from contextlib import contextmanager
from dataclasses import dataclass
import fcntl
import hashlib
from itertools import product
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import time

import compare
import exposure
from corpus import sha
from runner import LABELS, MODES, checksum, private_env, read_manifest, require, rows_for, settings, stage

VERSION = 9
SPLITS = ("all", "dev", "holdout", "timing")
RANKING = {"0": "off", "L": "lexical", "Q": "neural", "H": "hybrid"}
P2_KEYS = ("native_ranking", "native_semantic_search", "native_cold_resume")
REPLAY_UNAVAILABLE_FIELDS = ("semantic_calls", "cold_calls")
P2_FIELDS = (
    "intent_seen", "intent_unavailable", "rank_eligible", "rank_applied", "rank_fallback",
    "rank_lexical", "rank_neural", "rank_hybrid", *REPLAY_UNAVAILABLE_FIELDS, "queue_ns",
    "scoring_ns", "read_excluded", "rank_items",
)
EVIDENCE = ("rows.jsonl", "prefix.jsonl", "selections.jsonl", "process.json")
TRACE = "context_selection_v1.jsonl"
PLAN_NAME = "plan.json"
SEAL_NAME = "plan.sha256"
SCORER_TIMEOUT_MS = 60000
WORK_FIELDS = (*compare.WORK_FIELDS, "intent_seen", "intent_unavailable")


def protocol_files():
    names = ("matrix.py", "matrix_report.py", "compare.py", "exposure.py",
             "runner.py", "corpus.py", "cases.py", "quality.py")
    return {name: sha(Path(__file__).with_name(name)) for name in names}


@dataclass(frozen=True)
class Arm:
    base: str
    rank: str = "0"
    semantic: bool = False
    cold: bool = False

    @property
    def name(self):
        return (self.base + ("" if self.rank == "0" else "-" + self.rank)
                + ("-S" if self.semantic else "") + ("-K" if self.cold else ""))

    @property
    def mode(self):
        return MODES[self.base]

    def config(self, compaction):
        values = {k: v for k, v in compaction.items() if k not in P2_KEYS}
        for scope in ("models", "providers"):
            if scope in values:
                values[scope] = {
                    name: {k: v for k, v in options.items() if k not in P2_KEYS}
                    for name, options in values[scope].items()
                }
        if self.rank != "0":
            values["native_ranking"] = RANKING[self.rank]
        if self.semantic:
            values["native_semantic_search"] = True
        if self.cold:
            values["native_cold_resume"] = True
        return settings(values, self.mode)


def matrix_arms():
    rows = [Arm("A"), Arm("A0"), Arm("B"), Arm("B", semantic=True)]
    rows.extend(Arm(mode, rank, semantic, cold)
                for mode in ("C", "D")
                for rank, semantic, cold in product(RANKING, (False, True), (False, True))
                if mode == "D" or not cold)
    return {arm.name: arm for arm in rows}


ARMS = matrix_arms()


def private_directory(path):
    mode = path.lstat().st_mode
    require(stat.S_ISDIR(mode) and not mode & 0o077, "expected owner-only directory")
    return path


def private_file(path):
    mode = path.lstat().st_mode
    require(stat.S_ISREG(mode) and not mode & 0o077, f"expected owner-only file: {path.name}")
    return path


def atomic_text(path, text):
    fd, temporary = tempfile.mkstemp(prefix=f".{path.name}-", dir=path.parent)
    try:
        with os.fdopen(fd, "w", encoding="utf-8", newline="") as stream:
            stream.write(text)
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, path)
    finally:
        Path(temporary).unlink(missing_ok=True)


def atomic_json(path, value):
    atomic_text(path, json.dumps(value, sort_keys=True, indent=2, allow_nan=False) + "\n")


@contextmanager
def campaign_lock(out):
    fd = os.open(out / ".lock", os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
    try:
        private_file(out / ".lock")
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        yield fd
    finally:
        os.close(fd)


def executable(path):
    binary = path.resolve(strict=True)
    require(binary.is_file() and os.access(binary, os.X_OK), "probe must be executable")
    return {"path": str(binary), "sha256": sha(binary)}


def scorer_assets(path):
    require(path.is_absolute(), "scorer directory must be absolute")
    directory = path.resolve(strict=True)
    require(directory.is_dir(), "scorer directory missing")
    assets = {}
    for file in sorted(directory.rglob("*")):
        require(not file.is_symlink(), "symlinks in scorer directory are unsupported")
        if file.is_file():
            assets[str(file.relative_to(directory))] = sha(file)
        else:
            require(file.is_dir(), "scorer directory contains a non-file asset")
    require(assets, "scorer directory is empty")
    return {"path": str(directory), "sha256": checksum(assets), "files": len(assets)}


def load_inputs(path):
    manifest = read_manifest(private_file(path))
    config_path = path.parent / "compaction.json"
    config = compare.read_json(private_file(config_path)) if config_path.exists() else {}
    return manifest, config


def slots_for(splits, repeat, warmup, *, off_control=False):
    slots = []
    for split in splits:
        indices = (range(0 if warmup else 1, repeat + 1) if split == "timing" else (1,))
        for index in indices:
            names = ["A", "A0"] if off_control else list(ARMS)
            offset = index % len(names)
            for arm in names[offset:] + names[:offset]:
                slots.append(dict(slot=len(slots) + 1, split=split, index=index, arm=arm))
    return slots


def make_plan(manifest_path, base, candidate, splits, repeat, warmup, scorer_dir, scorer_device,
              *, off_control=False):
    path = manifest_path.resolve(strict=True)
    manifest, config = load_inputs(path)
    compare.integer(manifest["seed"])
    for session in manifest["sessions"]:
        compare.integer(session["requests_approx"])
        for label, values in compare.LABEL_VALUES.items():
            require(session[label] in values, f"invalid manifest {label}")
    samples = {}
    for split in splits:
        rows = rows_for(manifest, split)
        require(rows, f"empty selection: {split}")
        samples[split] = {"selection": checksum([r["alias"] for r in rows]), "sessions": len(rows),
                          "trees": len({r["tree"] for r in rows})}
    builds = {"base": executable(base), "candidate": executable(candidate)}
    require(builds["base"]["sha256"] != builds["candidate"]["sha256"], "base and candidate builds match")
    return dict(
        schema=VERSION, implementation=protocol_files(), off_control=off_control,
        manifest={"path": str(path), "sha256": sha(path), "seed": manifest["seed"]},
        builds=builds, scorer={"assets": scorer_assets(scorer_dir) if scorer_dir else None,
                               "device": scorer_device, "timeout_ms": SCORER_TIMEOUT_MS},
        settings={name: checksum(arm.config(config)) for name, arm in ARMS.items()
                  if not off_control or name in ("A", "A0")},
        splits=list(splits), repeat=repeat, warmup=warmup, samples=samples,
        slots=slots_for(splits, repeat, warmup, off_control=off_control),
    )


def freeze_plan(out, plan):
    path, seal = out / PLAN_NAME, out / SEAL_NAME
    if path.exists() or path.is_symlink():
        require(compare.read_json(private_file(path)) == plan, "different plan, choose a new output directory")
    else:
        require(not seal.exists() and not seal.is_symlink(), "plan digest exists without a plan")
        atomic_json(path, plan)
    digest = sha(path)
    if seal.exists() or seal.is_symlink():
        require(private_file(seal).read_text() == digest + "\n", "plan digest mismatch")
    else:
        atomic_text(seal, digest + "\n")
    return plan


def load_plan(out):
    path, seal = private_file(out / PLAN_NAME), private_file(out / SEAL_NAME)
    require(seal.read_text() == sha(path) + "\n", "plan digest mismatch")
    plan = compare.read_json(path)
    control = plan["off_control"]
    require(type(control) is bool and (not control or (
        plan["splits"] == ["all"] and not plan["warmup"] and plan["scorer"]["assets"] is None
    )), "invalid off-control scope")
    require(plan["schema"] == VERSION and set(plan["settings"]) == ({"A", "A0"} if control else set(ARMS)),
            "incompatible matrix plan")
    require(plan.get("implementation") == protocol_files(), "matrix implementation changed since plan")
    require(plan["slots"] == slots_for(plan["splits"], plan["repeat"], plan["warmup"],
                                      off_control=control), "invalid slot rotation")
    return plan


def verify_builds(plan):
    for build in plan["builds"].values():
        require(executable(Path(build["path"])) == build, "probe changed since plan")
    assets = plan["scorer"]["assets"]
    if assets:
        require(scorer_assets(Path(assets["path"])) == assets, "scorer assets changed since plan")


def verify_inputs(plan):
    path = Path(plan["manifest"]["path"])
    require(sha(private_file(path)) == plan["manifest"]["sha256"], "manifest changed since plan")
    manifest, config = load_inputs(path)
    configs = {name: ARMS[name].config(config) for name in plan["settings"]}
    require({name: checksum(value) for name, value in configs.items()} == plan["settings"],
            "settings changed since plan")
    selections = {split: rows_for(manifest, split) for split in plan["splits"]}
    require(all(checksum([r["alias"] for r in rows]) == plan["samples"][split]["selection"]
                for split, rows in selections.items()), "corpus selection changed since plan")
    return path, configs, selections


def run_path(out, slot):
    return out / f'{slot["arm"]}-{slot["split"]}-{slot["index"]}'


def identity(plan, slot):
    arm, split = slot["arm"], slot["split"]
    return dict(method=VERSION, manifest=plan["manifest"]["sha256"], seed=plan["manifest"]["seed"],
                build=plan["builds"]["base" if arm == "A" else "candidate"]["sha256"],
                selection=plan["samples"][split]["selection"], arm=arm, split=split,
                repeat=slot["index"], slot=slot["slot"], settings=plan["settings"][arm],
                plan=checksum(plan))


@dataclass
class OfflineRun:
    rows: dict
    sessions: dict
    scopes: dict
    traces: dict
    prefix_keys: bytes
    control_prefixes: bytes
    prefix_inputs: dict
    operations: dict
    timing: dict


def read_evidence(run, arm, hashes):
    require(set(EVIDENCE) <= hashes.keys() <= {*EVIDENCE, TRACE}, "invalid evidence index")
    for name, digest in hashes.items():
        require(compare.DIGEST.fullmatch(digest), "invalid evidence hash")
        private_file(run / name)
    for name in hashes.keys() - {"rows.jsonl", "prefix.jsonl"}:
        require(sha(run / name) == hashes[name], f"modified {name}")
    require((TRACE in hashes) == (run / TRACE).exists(), "trace index mismatch")
    diagnostic = compare.read_json(run / "process.json")
    require(diagnostic["exit_code"] == 0, "probe failed")
    rows, sessions, scopes = {}, {}, {}
    operations = defaultdict(list)
    for row in compare.json_lines(run / "rows.jsonl", hashes["rows.jsonl"]):
        metrics = compare.replay_row(row, schema=VERSION, extra=P2_FIELDS)
        alias = row["alias"]
        require(alias not in rows, "duplicate session alias")
        require(row["mode"] == arm.mode, "probe mode differs from the plan")
        require(compare.DIGEST.fullmatch(row["input_sha256"]), "invalid tool input digest")
        require(row["tool_handles"] == row["verified_generated_files"], "unverified staged original")
        require(not row["digests"] or arm.base in ("C", "D"), "unexpected digest")
        require(not row["forced_calls"] or arm.base == "D", "unexpected fold")
        require(not any(row[field] for field in REPLAY_UNAVAILABLE_FIELDS),
                "unexpected semantic or cold invocation on fixed replay")
        for field in REPLAY_UNAVAILABLE_FIELDS:
            metrics.pop(field)
        require(not row["rank_applied"] or arm.rank != "0", "ranking applied while off")
        scopes[alias] = exposure.labels(row)
        exposure.by_tool({}, row)
        exposure.timing(operations, row)
        require(type(row["issues"]) is list and all(re.fullmatch(r"[a-z][a-z0-9_]*", i) for i in row["issues"]),
                "invalid issue label")
        rows[alias] = {k: row[k] for k in (*LABELS, "input_sha256", "issues")}
        sessions[alias] = metrics
    require(sessions and sum(row["requests"] for row in sessions.values()) > 0
            and sum(row["history_bytes"] for row in sessions.values()) > 0, "no work observed")
    prefix_inputs = defaultdict(hashlib.sha256)

    def observe(row):
        require(compare.DIGEST.fullmatch(row["intent_sha256"]), "invalid intent fingerprint")
        alias = row["alias"]
        position = f'{row["request"]}:{row["source_prefix_messages"]}:'.encode()
        prefix_inputs[alias].update(position + bytes.fromhex(row["intent_sha256"]))

    traces, keys, fingerprints = compare.read_prefix(
        run / "prefix.jsonl", hashes["prefix.jsonl"], sessions, observe=observe)
    operations["prepare_ns"] = [m["prepare_ns"] for rows in traces.values() for _, _, m in rows]
    return OfflineRun(rows, sessions, scopes, traces, keys, fingerprints,
                      {alias: digest.hexdigest() for alias, digest in prefix_inputs.items()}, operations, {})


def evidence_counts(result):
    return dict(
        sessions=len(result.rows), trees=len({r["tree"] for r in result.rows.values()}),
        totals=compare.reduce_tree(list(result.sessions.values())),
        issues=dict(Counter(i for r in result.rows.values() for i in r["issues"])),
    )


def verify_selection(plan, slot, result, samples=None):
    selection = plan["samples"][slot["split"]]
    require(checksum(list(result.rows)) == selection["selection"], "selection digest mismatch")
    require(len(result.rows) == selection["sessions"], "session count mismatch")
    require(len({r["tree"] for r in result.rows.values()}) == selection["trees"], "tree count mismatch")
    if samples is not None:
        for sample in samples:
            row = result.rows[sample["alias"]]
            require(all(row[k] == sample[k] for k in LABELS), "session labels changed")


def parity_inputs(result):
    return {alias: checksum([
        [row[key] for key in LABELS],
        row["input_sha256"],
        [result.sessions[alias][key] for key in WORK_FIELDS],
        result.scopes[alias][:3],
        result.prefix_inputs.get(alias),
    ]) for alias, row in result.rows.items()}


def pairing_record(result):
    return dict(prefix_keys=result.prefix_keys.hex(), sources=parity_inputs(result))


def control_record(result):
    return dict(prefixes=result.control_prefixes.hex(),
                masks=checksum([[alias, [(uncertain, inferred) for uncertain, inferred, _ in traces]]
                                for alias, traces in sorted(result.traces.items())]))


def verify_pairing(out, plan, slot, result, *, register=False):
    checks = {"inputs": pairing_record(result)}
    if slot["arm"] in ("A", "A0"):
        checks["off"] = control_record(result)
    for key, record in checks.items():
        path = out / f'{slot["split"]}-{key}.json'
        expected = {"plan": checksum(plan), "result": record}
        if path.exists() or path.is_symlink():
            require(compare.read_json(private_file(path)) == expected, f"{key} fingerprint mismatch")
        else:
            require(register, f"missing {key} pairing record")
            atomic_json(path, expected)


def complete_run(out, plan, slot, samples=None):
    run = private_directory(run_path(out, slot))
    expected = identity(plan, slot)
    require(compare.read_json(private_file(run / "intent.json")) == expected, "run intent differs from plan")
    summary = compare.read_json(private_file(run / "summary.json"))
    require(summary["identity"] == expected, "run summary differs from plan")
    result = read_evidence(run, ARMS[slot["arm"]], compare.obj(summary["hashes"]))
    verify_selection(plan, slot, result, samples)
    require(all(summary[k] == value for k, value in evidence_counts(result).items()), "invalid summary totals")
    result.timing = {field: compare.number(summary[field]) for field in compare.TIMING_FIELDS}
    for name in ("load_before", "load_after"):
        values = summary[name]
        require(type(values) is list and len(values) == 3, "invalid load average")
        result.timing[name] = [compare.number(value) for value in values]
    if "host" in summary:
        result.timing["host"] = compare.obj(summary["host"])
    verify_pairing(out, plan, slot, result)
    return result


def launch(binary, scratch, run, env, inputs, lock_fd):
    payload = "".join(json.dumps(r) + "\n" for r in inputs).encode()
    start_load = os.getloadavg()
    before = time.perf_counter_ns()
    with (run / "rows.jsonl").open("xb") as output, tempfile.TemporaryFile(dir=scratch) as errors:
        process = subprocess.Popen([binary], cwd=scratch, env=env, stdin=subprocess.PIPE,
                                   stdout=output, stderr=errors, pass_fds=(lock_fd,))
        try:
            with process.stdin:
                process.stdin.write(payload)
            _, status, usage = os.wait4(process.pid, 0)
            process.returncode = os.waitstatus_to_exitcode(status)
        except BrokenPipeError:
            _, status, usage = os.wait4(process.pid, 0)
            process.returncode = os.waitstatus_to_exitcode(status)
        finally:
            if process.returncode is None:
                process.kill()
                process.wait()
        elapsed = time.perf_counter_ns() - before
        errors.seek(0)
        atomic_json(run / "process.json", dict(
            exit_code=process.returncode, stderr_bytes=os.fstat(errors.fileno()).st_size,
            stderr_sha256=hashlib.file_digest(errors, "sha256").hexdigest(),
        ))
    require(process.returncode == 0, "probe failed, see process.json")
    host = os.uname()
    return dict(elapsed_ns=elapsed, cpu_sec=usage.ru_utime + usage.ru_stime,
                rss_bytes=usage.ru_maxrss * (1 if sys.platform == "darwin" else 1024),
                load_before=start_load, load_after=os.getloadavg(),
                host=dict(system=host.sysname, release=host.release, machine=host.machine,
                          logical_cpus=os.cpu_count()))


def discard_replica(run):
    scratch = run / "replica"
    if scratch.exists() or scratch.is_symlink():
        private_directory(scratch)
        try:
            trace = scratch / "data" / TRACE
            if trace.exists():
                private_file(trace).rename(run / TRACE)
        finally:
            shutil.rmtree(scratch)


def run_slot(out, plan, slot, manifest_path, config, samples, lock_fd):
    run = run_path(out, slot)
    expected = identity(plan, slot)
    if run.exists() or run.is_symlink():
        private_directory(run)
        if (run / "summary.json").exists() or (run / "summary.json").is_symlink():
            return complete_run(out, plan, slot, samples)
        require(compare.read_json(private_file(run / "intent.json")) == expected, "unexpected unfinished slot")
        discard_replica(run)
        run.rename(out / f"{run.name}.incomplete-{time.time_ns()}")
    pending = Path(tempfile.mkdtemp(prefix=".slot-", dir=out))
    try:
        atomic_json(pending / "intent.json", expected)
        pending.rename(run)
    finally:
        if pending.exists():
            shutil.rmtree(pending)
    scratch = run / "replica"
    scratch.mkdir(mode=0o700)
    try:
        env = private_env(scratch)
        home = Path(env["JCODE_HOME"])
        (home / "config.toml").write_text(config)
        env.update(NATIVE_CONTEXT_REPLAY_VERSION=str(VERSION), NATIVE_CONTEXT_VARIANT=slot["arm"],
                   NATIVE_CONTEXT_REPLAY_FINGERPRINTS=str(run / "prefix.jsonl"),
                   NATIVE_CONTEXT_REPLAY_SELECTIONS=str(run / "selections.jsonl"),
                   JCODE_CONTEXT_SELECTION_TRACE="1",
                   JCODE_CONTEXT_SCORER_DEVICE=plan["scorer"]["device"],
                   JCODE_CONTEXT_SCORER_TIMEOUT_MS=str(SCORER_TIMEOUT_MS))
        if plan["scorer"]["assets"]:
            env["JCODE_CONTEXT_SCORER_DIR"] = plan["scorer"]["assets"]["path"]
        inputs = [stage(s, home / "staged", manifest_path.parent / "snapshot") for s in samples]
        build = plan["builds"]["base" if slot["arm"] == "A" else "candidate"]
        timing = launch(build["path"], scratch, run, env, inputs, lock_fd)
    finally:
        discard_replica(run)
    hashes = {name: sha(private_file(run / name)) for name in EVIDENCE}
    if (run / TRACE).exists():
        hashes[TRACE] = sha(private_file(run / TRACE))
    result = read_evidence(run, ARMS[slot["arm"]], hashes)
    verify_selection(plan, slot, result, samples)
    verify_pairing(out, plan, slot, result, register=True)
    atomic_json(run / "summary.json", dict(identity=expected, hashes=hashes, **timing, **evidence_counts(result)))
    result.timing = timing
    return result


def run_batch(out, plan, args, lock_fd):
    verify_builds(plan)
    source, configs, selections = verify_inputs(plan)
    selected = [slot for slot in plan["slots"]
                if slot["slot"] >= args.start
                and (args.split is None or slot["split"] == args.split)
                and (args.arms is None or slot["arm"] in args.arms)
                and (args.indices is None or slot["index"] in args.indices)]
    require(selected, "no slots match the requested selection")
    for slot in selected:
        result = run_slot(out, plan, slot, source, configs[slot["arm"]], selections[slot["split"]], lock_fd)
        print(json.dumps(dict(**slot, sessions=len(result.sessions),
                              requests=sum(row["requests"] for row in result.sessions.values()),
                              elapsed_ns=result.timing["elapsed_ns"])), flush=True)


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_mutually_exclusive_group(required=True)
    commands.add_argument("--plan", action="store_true", help="freeze inputs and slot order without running probes")
    commands.add_argument("--run", action="store_true", help="run or verify selected slots in a frozen plan")
    commands.add_argument("--report", action="store_true", help="summarize complete slots in a frozen plan")
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--manifest", type=Path)
    parser.add_argument("--base-probe", type=Path)
    parser.add_argument("--probe", type=Path)
    parser.add_argument("--scorer-dir", type=Path)
    parser.add_argument("--scorer-device", choices=("metal", "cpu"))
    parser.add_argument("--split", choices=SPLITS)
    parser.add_argument("--off-control", action="store_true",
                        help="freeze only A and A0 for a separate build without the optional dependency")
    parser.add_argument("--repeat", type=int, help="number of timed cycles to freeze")
    parser.add_argument("--warmup", action="store_true", help="include cycle 0 in an explicit timing plan")
    parser.add_argument("--arms", nargs="+", choices=ARMS)
    parser.add_argument("--start", type=int, default=1, help="first absolute slot number, starting at 1")
    parser.add_argument("--indices", nargs="+", type=int, help="run only specified cycle indices, 0 for warmup")
    parser.add_argument("--final", action="store_true", help="require every planned run and pair")
    args = parser.parse_args()
    if args.final and not args.report:
        parser.error("--final requires --report")
    if args.off_control and not (args.plan and args.split == "all" and not args.scorer_dir
                                 and not args.scorer_device):
        parser.error("--off-control requires --plan --split all without scorer options")
    if args.plan:
        if not (args.manifest and args.base_probe and args.probe):
            parser.error("--plan requires --manifest, --base-probe and --probe")
        if args.arms or args.start != 1 or args.indices:
            parser.error("slot selection requires --run")
        if args.split not in (None, "timing") and (args.warmup or args.repeat is not None):
            parser.error("--warmup and --repeat require a timing selection")
        if args.repeat is not None and args.repeat < 1:
            parser.error("--repeat must be positive")
    elif any((args.manifest, args.base_probe, args.probe, args.scorer_dir, args.scorer_device,
              args.repeat is not None, args.warmup)):
        parser.error("pass frozen input options only to --plan")
    if args.report and (args.split or args.arms or args.start != 1 or args.indices):
        parser.error("reports always cover the frozen plan")
    if args.start < 1 or (args.indices and min(args.indices) < 0):
        parser.error("slot and cycle indices are out of range")
    try:
        out = compare.safe_output(args.out)
        with campaign_lock(out) as lock_fd:
            if args.plan:
                source = args.manifest.resolve(strict=True)
                require(not out.is_relative_to(source.parent / "snapshot"), "output is inside frozen snapshot")
                plan = make_plan(source, args.base_probe, args.probe,
                                 (args.split,) if args.split else ("all", "timing"),
                                 args.repeat if args.repeat is not None else 5,
                                 args.warmup or args.split is None, args.scorer_dir, args.scorer_device or "cpu",
                                 off_control=args.off_control)
                freeze_plan(out, plan)
                print(json.dumps({"planned": len(plan["slots"]), "sha256": sha(out / PLAN_NAME)}))
            elif args.run:
                run_batch(out, load_plan(out), args, lock_fd)
            else:
                from matrix_report import report
                report(out, load_plan(out), final=args.final)
    except (OSError, ValueError, TypeError, KeyError) as exc:
        parser.exit(1, f"matrix: {exc}\n")


if __name__ == "__main__":
    main()
