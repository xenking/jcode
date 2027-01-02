#!/usr/bin/env python3
"""Run the same verified, local snapshot through isolated Jcode replay binaries."""

import argparse
from collections import Counter, defaultdict
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time

from corpus import SNAP, dump, sha

MODES = {"A": "off", "A0": "off", "B": "links", "C": "digest", "D": "fold"}
LABELS = ("alias", "tree", "split", "role", "profile", "family")
SNAPSHOT_VERSION = 3
VERSION = 8


def require(ok, reason):
    if not ok:
        raise ValueError(reason)


def checksum(data):
    return hashlib.sha256(json.dumps(data, sort_keys=True).encode()).hexdigest()


def safe_output(directory):
    path = directory.resolve()
    require(not any((p / ".git").exists() for p in [path, *path.parents]), "keep output outside Git")
    path.mkdir(exist_ok=True, parents=True, mode=0o700)
    require(path.stat().st_mode & 0o077 == 0, "use a private output directory")
    return path


def read_manifest(path, verify=True):
    path = path.resolve()
    require(not path.stat().st_mode & 0o077, "manifest requires owner-only permissions")
    manifest = json.loads(path.read_bytes())
    require(manifest["version"] == SNAPSHOT_VERSION and manifest["sessions"], "unsupported or empty manifest")
    root = path.parent / "snapshot"
    require(root.resolve() == root and root.is_dir(), "not a local snapshot")
    config = path.parent / "compaction.json"
    require(not config.is_symlink(), "unsafe settings path")
    if "compaction_sha256" in manifest:
        require((sha(config) if config.is_file() else None) == manifest["compaction_sha256"],
                "changed compaction settings")
    labels, trees = set(), {}
    expected = dict(manifest["extra"])
    for row in manifest["sessions"]:
        require(SNAP.fullmatch(row["id"]) and row["alias"] not in labels, "invalid identity")
        require(all(re.fullmatch("[a-f0-9]{20}", row[key]) for key in ("alias", "tree")), "invalid label")
        labels.add(row["alias"])
        require(trees.setdefault(row["tree"], row["split"]) == row["split"], "split tree")
        for file in row["files"]:
            rel = file["path"]
            require(rel not in expected and not Path(rel).is_absolute() and ".." not in Path(rel).parts,
                    "unsafe or duplicate file")
            expected[rel] = file["sha256"]
            if verify:
                require(root.joinpath(rel).stat().st_mtime_ns == file["mtime_ns"], "changed mtime")
    require(set(trees) <= labels, "missing coordinator")
    for rel, digest in expected.items():
        f = root / rel
        require(f.resolve().is_relative_to(root) and f.resolve() == f and f.is_file(), "unsafe snapshot path")
        if verify:
            require(sha(f) == digest, "corrupt snapshot")
    return manifest


def settings(compaction, mode):
    def toml(v):
        if isinstance(v, dict):
            return "{ " + ", ".join(json.dumps(k) + " = " + toml(x) for k, x in v.items()) + " }"
        return json.dumps(v, ensure_ascii=False, allow_nan=False)
    values = dict(compaction)
    values.pop("native_context", None)
    for category in ("models", "providers"):
        if category in values:
            values[category] = {name: {k: v for k, v in opts.items() if k != "native_context"}
                                for name, opts in values[category].items()}
    if mode != "off":
        values["native_context"] = mode
    return "[compaction]\n" + "".join(f"{json.dumps(k)} = {toml(v)}\n" for k, v in values.items())


def private_env(root):
    home, jhome, runtime = (root / x for x in ("home", "data", "run"))
    for p in (home, jhome, runtime):
        p.mkdir(mode=0o700)
    return dict(PATH=os.defpath, HOME=str(home), LANG="en_US.UTF-8", TMPDIR=str(runtime),
                JCODE_HOME=str(jhome), JCODE_RUNTIME_DIR=str(runtime), XDG_RUNTIME_DIR=str(runtime),
                JCODE_SOCKET=str(runtime / "private.sock"), JCODE_RUN_MCP="0", JCODE_HOOKS_DISABLED="1", JCODE_NO_TELEMETRY="1",
                JCODE_TEST_SESSION="1", JCODE_NO_MENUBAR="1", JCODE_NO_AUTO_UPDATE="1",
                JCODE_MEMORY_ENABLED="false", JCODE_MEMORY_SIDECAR_ENABLED="false",
                JCODE_DEBUG_CMD_PATH=str(runtime / "debug.cmd"),
                JCODE_DEBUG_RESPONSE_PATH=str(runtime / "debug.response"),
                GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")


def validate(answer, facts, expected_actions, expected_prefix):
    errors = []
    if any(fact not in answer["text"] for fact in facts):
        errors.append("missing_fact")
    if answer["actions"] != expected_actions:
        errors.append("wrong_action_sequence")
    if answer["prefix"] != expected_prefix:
        errors.append("changed_prefix")
    return errors


def controls():
    good = {"text": "active v2, E0425 at src/lib.rs:34", "actions": ["read_result"], "prefix": "111abc"}
    def check(row):
        return validate(row, ("v2", "E0425", "src/lib.rs:34"), ["read_result"], "111abc")
    require(not check(good), "positive control")
    bad = dict(missing_fact={"text": "active v2, src/lib.rs:34"},
               wrong_action_sequence={"actions": ["read_result"] * 2}, changed_prefix={"prefix": "111abd"})
    for name, override in bad.items():
        require(check({**good, **override}) == [name], "insensitive validator")
    return dict(accepted=1, rejected=list(bad))


def rows_for(manifest, split):
    rows = manifest["sessions"]
    if split in ("dev", "holdout"):
        return [s for s in rows if s["split"] == split]
    if split == "all":
        return rows
    pool = defaultdict(list)
    for row in rows:
        if row["split"] != "dev":
            continue
        n = row["requests_approx"]
        key = (row["role"], row["family"], "short" if n <= 5 else "long" if n >= 30 else "mid",
               row["compressed"])
        pool[key].append(row)
    selected = [sorted(v, key=lambda r: (r["requests_approx"], r["alias"]))[len(v) // 2] for v in pool.values()]
    return sorted(selected, key=lambda r: r["alias"])


def stage(sample, root, corpus):
    for file in sample["files"]:
        rel = file["path"]
        if rel.endswith(".tool-surface"):
            continue
        target = root / rel
        target.parent.mkdir(parents=True, mode=0o700, exist_ok=True)
        shutil.copyfile(corpus / rel, target)
        os.utime(target, ns=(file["mtime_ns"], file["mtime_ns"]))
    return {**{k: sample[k] for k in LABELS}, "file": str(root / "sessions" / (sample["id"] + ".json"))}


def read_rows(path):
    with path.open() as f:
        return [json.loads(line) for line in f]


def run_one(manifest_file, manifest, out, binary, arm, split, repeat):
    binary = binary.resolve(strict=True)
    samples = rows_for(manifest, split)
    require(samples, "empty selection")
    settings_file = manifest_file.parent / "compaction.json"
    config = settings(json.loads(settings_file.read_bytes()) if settings_file.is_file() else {}, MODES[arm])
    identity = dict(method=VERSION, manifest=sha(manifest_file), build=sha(binary), arm=arm, split=split,
                    repeat=repeat, selection=checksum([r["alias"] for r in samples]),
                    settings=checksum(config), seed=manifest["seed"])
    run = out / f"{arm}-{split}-{repeat}"
    if (run / "summary.json").exists():
        result = json.loads((run / "summary.json").read_bytes())
        require(result["identity"] == identity, "different inputs or binary, choose a new output directory")
        for f in ("prefix.jsonl", "rows.jsonl"):
            require(sha(run / f) == result["hashes"][f], "modified results")
        return result
    if run.exists():
        require((run / "intent.json").is_file()
                and json.loads((run / "intent.json").read_bytes()) == identity, "incompatible unfinished run")
        run.rename(out / f"{run.name}.incomplete-{time.time_ns()}")
    run.mkdir(mode=0o700, parents=True, exist_ok=False)
    dump(run / "intent.json", identity)
    with tempfile.TemporaryDirectory(prefix="jc-context-", dir=out) as temp:
        root = Path(temp).resolve()
        env = private_env(root)
        home = Path(env["JCODE_HOME"])
        (home / "config.toml").write_text(config)
        env.update(NATIVE_CONTEXT_REPLAY_FINGERPRINTS=str(run / "prefix.jsonl"),
                   NATIVE_CONTEXT_VARIANT=arm)
        inputs = [stage(s, home / "staged", manifest_file.parent / "snapshot") for s in samples]
        payload = "".join(json.dumps(r) + "\n" for r in inputs).encode()
        start_load = os.getloadavg()
        before = time.perf_counter_ns()
        with (run / "rows.jsonl").open("xb") as out_file, tempfile.TemporaryFile() as errors:
            process = subprocess.Popen([binary], cwd=root, env=env, stdin=subprocess.PIPE,
                                       stdout=out_file, stderr=errors)
            try:
                try:
                    with process.stdin:
                        process.stdin.write(payload)
                except BrokenPipeError:
                    # The probe already exited. Preserve its status and diagnostic.
                    pass
                pid, status, usage = os.wait4(process.pid, 0)
                process.returncode = os.waitstatus_to_exitcode(status)
            finally:
                if process.returncode is None:
                    process.kill()
                    process.wait()
            elapsed = time.perf_counter_ns() - before
            errors.seek(0)
            diagnostic = dict(exit_code=process.returncode, stderr_bytes=os.fstat(errors.fileno()).st_size,
                              stderr_sha256=hashlib.file_digest(errors, "sha256").hexdigest())
        dump(run / "process.json", diagnostic)
        require(process.returncode == 0, "probe failed, see process.json")
        rows = read_rows(run / "rows.jsonl")
        require([r["alias"] for r in rows] == [r["alias"] for r in samples], "incomplete session set")
        for sample, row in zip(samples, rows):
            require(row.get("schema") == VERSION, "wrong measurement schema")
            require(row.get("mode") == MODES[arm], "arm differs from effective configuration")
            require(re.fullmatch("[a-f0-9]{64}", row["input_sha256"]), "bad offer fingerprint")
            for key, count, total in (("dispatch_samples_ns", "tool_offers", "write_ns"),
                                      ("digest_samples_ns", "digests", "digest_write_ns")):
                require(len(row[key]) == row[count] and sum(row[key]) == row[total], "inconsistent dispatch timing")
            require(row["tool_handles"] == row["verified_generated_files"], "unverified original")
            require(not row.get("digests") or arm in ("C", "D"), "unexpected digest")
            require(not row.get("forced_calls") or arm == "D", "unexpected fold")
            require(all(row[k] == sample[k] for k in LABELS), "incorrect identity")
        fields = ("requests", "tool_results", "source_tool_results", "history_tokens", "history_bytes",
                  "tool_bytes", "common_prefix_bytes", "warm_delta_bytes", "cold_prefix_bytes", "errors",
                  "partial", "verified_originals", "missing_originals", "unknown_originals",
                  "inherited_responses", "omitted_responses", "uncertain_history_requests",
                  "load_ns", "replay_ns", "original_read_ns", "measure_ns", "prepare_ns",
                  "tool_eligible", "tool_offers", "tool_runs", "tool_handles",
                  "verified_generated_files", "tool_gate_errors", "tool_matches_missing", "tool_nested_skipped",
                  "tool_inherited_skipped", "tool_output_mismatches", "tool_raw_bytes", "tool_guarded_bytes",
                  "artifact_files", "artifact_bytes", "fold_probes", "fold_rejections", "fold_ns",
                  "projected_requests", "forced_before_tokens", "forced_after_tokens", "forced_suffix_tokens",
                  "forced_request_tokens", "forced_request_bytes",
                  "hints", "hint_bytes", "fold_denied", "no_candidate", "fold_rejected_control",
                  "digest_input_bytes", "digest_output_bytes", "digest_write_ns",
                  "error_results_bypassed", "metadata_unavailable", "digests", "fold_offers", "folds", "declined", "forced_calls",
                  "write_ns", "search_ns", "restore_ns", "restores", "restored_bytes")
        totals = {k: sum(r[k] for r in rows) for k in fields if all(k in r for r in rows)}
        n = Counter()
        with (run / "prefix.jsonl").open() as f:
            for line in f:
                row = json.loads(line)
                n[row["alias"]] += 1
                require(row["request"] == n[row["alias"]] and re.fullmatch("[0-9a-f]{64}", row["sha256"]),
                        "bad fingerprint or request sequence")
        require(n == Counter({r["alias"]: r["requests"] for r in rows}), "missing requests")
        require(totals["requests"] and totals["history_bytes"], "no work observed")
        result = dict(identity=identity, sessions=len(rows), trees=len({r["tree"] for r in rows}),
                      totals=totals, peak_tokens=max(r["peak_tokens"] for r in rows),
                      issues=Counter(i for r in rows for i in r["issues"]),
                      load_before=start_load, load_after=os.getloadavg(), elapsed_ns=elapsed,
                      cpu_sec=usage.ru_utime + usage.ru_stime,
                      rss_bytes=usage.ru_maxrss * (1 if sys.platform == "darwin" else 1024),
                      hashes={k: sha(run / k) for k in ("prefix.jsonl", "rows.jsonl")})
        dump(run / "summary.json", result)
        return result


def main():
    os.umask(0o077)
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--manifest", type=Path)
    p.add_argument("--out", type=Path)
    p.add_argument("--base-probe", type=Path)
    p.add_argument("--probe", type=Path)
    p.add_argument("--arms", nargs="+", choices=MODES, default=list(MODES))
    p.add_argument("--split", choices=["all", "dev", "holdout", "timing"], default="dev")
    p.add_argument("--repeat", type=int, default=1)
    p.add_argument("--warmup", action="store_true")
    p.add_argument("--controls", action="store_true")
    a = p.parse_args()
    checks = controls()
    if a.controls:
        print(json.dumps(checks))
        return
    if not a.manifest or not a.out or not (a.base_probe or a.probe) or a.repeat < 1:
        p.error("pass a manifest, an output directory and binaries for the chosen variants")
    out = safe_output(a.out)
    manifest = read_manifest(a.manifest)
    for index in range(0 if a.warmup else 1, a.repeat + 1):
        offset = index % len(a.arms)
        for arm in a.arms[offset:] + a.arms[:offset]:
            binary = a.base_probe if arm == "A" else a.probe
            require(binary is not None, "missing probe")
            r = run_one(a.manifest, manifest, out, binary, arm, a.split, index)
            print(json.dumps(dict(arm=arm, split=a.split, repeat=index, sessions=r["sessions"],
                                  requests=r["totals"]["requests"], errors=r["totals"]["errors"],
                                  elapsed_s=r["elapsed_ns"] / 1e9)), flush=True)


if __name__ == "__main__":
    main()
