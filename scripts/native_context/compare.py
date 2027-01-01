#!/usr/bin/env python3
"""Validate and compare private native-context replay and subscription measurement runs."""

import argparse
from collections import Counter, defaultdict
import csv
from dataclasses import dataclass
import hashlib
import json
import math
import os
from pathlib import Path
import random
import re
from statistics import median

import campaign
import exposure
from cases import TYPES
from corpus import PROFILES, dump
from runner import LABELS, checksum, require, safe_output

ARMS = ("A", "A0", "B", "C", "D")
PAIRS = (("A0", "A"), ("B", "A"), ("C", "B"), ("C", "A"), ("D", "C"), ("D", "A"))
SEED = 30122026
RESAMPLES = 2000
SCHEMA = 8
DIGEST = re.compile(r"[a-f0-9]{64}")
ALIAS = re.compile(r"[a-f0-9]{20}")
LABEL_VALUES = {
    "split": {"dev", "holdout"},
    "role": {"main", "worker"},
    "profile": PROFILES | {"custom"},
    "family": {"openai", "claude", "deepseek", "gemini", "qwen", "kimi", "unknown"},
}
REQUIRED = tuple("""
    requests source_messages source_tool_results history_tokens history_bytes tool_results tool_bytes
    common_prefix_bytes warm_delta_bytes cold_prefix_bytes peak_bytes peak_tokens active_messages
    peak_active_messages errors partial load_ns replay_ns prepare_ns measure_ns original_read_ns
    elapsed_ns verified_originals missing_originals unknown_originals inherited_responses
    omitted_responses uncertain_history_requests
""".split())
OPTIONAL = tuple("""
    verified_original_bytes unconfirmed_tail compaction_events checkpoint_requests
    tool_bytes_after_history_loss tool_eligible tool_offers tool_runs tool_handles
    verified_generated_files tool_gate_errors tool_matches_missing tool_nested_skipped
    tool_inherited_skipped tool_output_mismatches tool_raw_bytes tool_guarded_bytes
    eligible digests digest_input_bytes digest_output_bytes folds fold_offers forced_calls declined
    projected_requests write_ns search_ns restore_ns restores restored_bytes artifact_bytes
    artifact_files fold_probes fold_rejections fold_ns forced_before_tokens forced_after_tokens
    forced_suffix_tokens digest_write_ns error_results_bypassed metadata_unavailable
    hints hint_bytes fold_denied no_candidate fold_rejected_control forced_request_tokens forced_request_bytes
""".split())
BOOL_FIELDS = {"partial", "unconfirmed_tail"}
PEAK_FIELDS = {"peak_bytes", "peak_tokens", "peak_active_messages"}
WORK_FIELDS = ("requests", "source_messages", "source_tool_results", "tool_offers", "tool_raw_bytes",
               "tool_eligible", "metadata_unavailable")
PREFIX_FIELDS = ("history_bytes", "history_tokens", "common_prefix_bytes", "active_messages",
                 "tool_results", "tool_bytes", "prepare_ns")
TIMING_FIELDS = ("elapsed_ns", "cpu_sec", "rss_bytes")


@dataclass
class Run:
    identity: dict
    labels: dict
    sessions: dict
    traces: dict
    prefix_keys: bytes
    prefix_hashes: bytes
    offers: bytes
    timing: dict
    scope: dict
    by_tool: dict
    operations: dict


def integer(value):
    require(type(value) is int and value >= 0, "invalid nonnegative integer")
    return value


def number(value):
    require(type(value) in (int, float) and math.isfinite(value) and value >= 0,
            "invalid nonnegative number")
    return value


def obj(value):
    require(isinstance(value, dict), "expected an object")
    return value


def read_json(path):
    return obj(json.loads(path.read_bytes()))


def json_lines(path, expected):
    require(DIGEST.fullmatch(expected), "invalid file checksum")
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for line in stream:
            digest.update(line)
            yield obj(json.loads(line))
    require(digest.hexdigest() == expected, f"checksum mismatch for {path.name}")


def replay_row(row, *, schema=SCHEMA, extra=()):
    require(row["schema"] == schema, "unsupported replay schema")
    require(all(ALIAS.fullmatch(row[k]) for k in ("alias", "tree")), "invalid replay alias")
    for key, allowed in LABEL_VALUES.items():
        require(row[key] in allowed, f"invalid replay {key}")
    metrics = {key: row[key] for key in (*REQUIRED, *extra)}
    metrics.update({key: row[key] for key in OPTIONAL if key in row})
    for key, value in metrics.items():
        if key in BOOL_FIELDS:
            require(type(value) is bool, f"invalid replay {key}")
            metrics[key] = int(value)
        else:
            integer(value)
    return metrics


def read_prefix(path, expected, sessions, *, observe=None):
    previous, counts = {}, Counter()
    by_alias = defaultdict(Counter)
    traces, observed = defaultdict(list), Counter()
    keys, fingerprints = hashlib.sha256(), hashlib.sha256()
    for row in json_lines(path, expected):
        alias = row["alias"]
        require(alias in sessions, "unpaired prefix alias")
        if observe is not None:
            observe(row)
        counts[alias] += 1
        require(integer(row["request"]) == counts[alias], "invalid prefix sequence")
        require(type(row["history_uncertain"]) is type(row["inferred_envelope"]) is bool
                and DIGEST.fullmatch(row["sha256"]),
                "invalid prefix fingerprint")
        key = f'{alias}:{row["request"]}:{integer(row["source_prefix_messages"])}\n'.encode()
        keys.update(key)
        fingerprints.update(key + bytes.fromhex(row["sha256"]))
        metrics = {field: integer(row[field]) for field in PREFIX_FIELDS}
        history, common = metrics["history_bytes"], metrics["common_prefix_bytes"]
        require(common <= min(history, previous.get(alias, 0)), "invalid common prefix length")
        previous[alias] = history
        metrics.update(requests=1, warm_delta_bytes=history - common,
                       cold_prefix_bytes=history if counts[alias] == 1 else 0)
        by_alias[alias].update(metrics)
        observed[alias] += row["history_uncertain"]
        traces[alias].append((row["history_uncertain"], row["inferred_envelope"], metrics))
    for alias, session in sessions.items():
        for field in (*PREFIX_FIELDS, "requests", "warm_delta_bytes", "cold_prefix_bytes"):
            require(by_alias[alias][field] == session[field], f"prefix work mismatch for {field}")
        require(observed[alias] == session["uncertain_history_requests"],
                "prefix uncertainty mismatch")
    return traces, keys.digest(), fingerprints.digest()


def load_run(root, arm, split, repeat):
    path = root / f"{arm}-{split}-{repeat}"
    summary = read_json(path / "summary.json")
    identity = obj(summary["identity"])
    require(identity == read_json(path / "intent.json"), "run intent and summary differ")
    require(identity["method"] == SCHEMA and identity["arm"] == arm and identity["split"] == split
            and integer(identity["repeat"]) == repeat, "incompatible run identity")
    require(all(DIGEST.fullmatch(identity[k]) for k in ("manifest", "build", "selection", "settings")),
            "invalid run identity digest")
    integer(identity["seed"])
    hashes = obj(summary["hashes"])
    labels, sessions, scope, by_tool = {}, {}, {}, {}
    operations = defaultdict(list)
    offers = hashlib.sha256()
    for row in json_lines(path / "rows.jsonl", hashes["rows.jsonl"]):
        metrics = replay_row(row)
        alias = row["alias"]
        require(alias not in sessions, "duplicate session alias")
        require(DIGEST.fullmatch(row["input_sha256"]), "invalid tool input digest")
        offers.update(alias.encode() + bytes.fromhex(row["input_sha256"]))
        sessions[alias] = metrics
        labels[alias] = tuple(row[k] for k in LABELS[1:])
        scope[alias] = exposure.labels(row)
        exposure.by_tool(by_tool, row)
        exposure.timing(operations, row)
    require(sessions and identity["selection"] == checksum(list(sessions)), "selection mismatch")
    require(integer(summary["sessions"]) == len(sessions), "session count mismatch")
    trees = {}
    for tree, cohort, *_ in labels.values():
        require(trees.setdefault(tree, cohort) == cohort, "tree crossed splits")
    require(integer(summary["trees"]) == len(trees), "tree count mismatch")
    if split == "all":
        require(trees.keys() <= sessions.keys() and all(labels[tree][0] == tree for tree in trees),
                "missing tree root")
    totals = obj(summary["totals"])
    require(all(integer(totals[k]) > 0 for k in ("requests", "history_bytes")), "no work observed")
    for key in set(totals) & set(REQUIRED + OPTIONAL):
        require(all(key in row for row in sessions.values()) and
                integer(totals[key]) == sum(row[key] for row in sessions.values()),
                f"summary total mismatch for {key}")
    require(integer(summary["peak_tokens"]) == max(row["peak_tokens"] for row in sessions.values()),
            "summary peak mismatch")
    traces, keys, fingerprints = read_prefix(path / "prefix.jsonl", hashes["prefix.jsonl"], sessions)
    operations["prepare_ns"] = [m["prepare_ns"] for rows in traces.values() for _, _, m in rows]
    timing = {field: number(summary[field]) for field in TIMING_FIELDS}
    return Run(identity, labels, sessions, traces, keys, fingerprints, offers.digest(), timing,
               scope, by_tool, operations)


def load_group(root, split, repeat):
    base = load_run(root, "A", split, repeat)
    runs = {"A": base}
    runs.update({arm: load_run(root, arm, split, repeat) for arm in ARMS[1:]})
    off = runs["A0"]
    for arm, run in runs.items():
        require(all(run.identity[k] == base.identity[k] for k in ("manifest", "seed", "method", "selection")),
                f"run identity parity failed for {arm}")
        require(run.labels == base.labels and run.prefix_keys == base.prefix_keys,
                f"request join parity failed for {arm}")
        require(run.offers == base.offers, f"ordered tool input mismatch for {arm}")
        require(all(run.scope[alias][:3] == base.scope[alias][:3] for alias in run.labels),
                f"route or profile decision differs in {arm}")
        require(all(all(row[k] == base.sessions[alias][k] for k in WORK_FIELDS)
                    for alias, row in run.sessions.items()), f"source work parity failed for {arm}")
        if arm != "A":
            require(run.identity["build"] == off.identity["build"], f"build parity failed for {arm}")
    require(base.identity["settings"] == off.identity["settings"], "A/A0 settings differ")
    require(base.prefix_hashes == off.prefix_hashes, "A/A0 prefix fingerprints differ")
    return runs


def percentile(ordered, q):
    position = (len(ordered) - 1) * q
    lo, hi = math.floor(position), math.ceil(position)
    return ordered[lo] + (position - lo) * (ordered[hi] - ordered[lo])


def interval(values):
    if not values:
        return None
    ordered = sorted(values)
    return [percentile(ordered, 0.025), percentile(ordered, 0.975)]


def percent(delta, baseline):
    return 100 * delta / baseline if baseline else None


def sum_product(a, b):
    return sum(x * y for x, y in zip(a, b))


dot = getattr(math, "sumprod", sum_product)


class Bootstrap:
    def __init__(self):
        self.weights = None
        self.size = None

    def sums(self, values):
        size = len(values)
        if len(set(values)) == 1:
            return [values[0] * size] * RESAMPLES
        if self.size != size:
            rng = random.Random(SEED)
            self.size = size
            self.weights = []
            for _ in range(RESAMPLES):
                counts = [0] * size
                for index in rng.choices(range(size), k=size):
                    counts[index] += 1
                self.weights.append(counts)
        return [dot(values, counts) for counts in self.weights]


def estimate(left, right, bootstrap, cache):
    observed_left, observed_right = sum(left), sum(right)
    observed_delta = observed_left - observed_right
    for values in (left, right):
        if values not in cache:
            cache[values] = bootstrap.sums(values)
    differences = [a - b for a, b in zip(cache[left], cache[right])]
    percentages = [percent(d, b) for d, b in zip(differences, cache[right]) if b]
    return dict(trees=len(left), observed=observed_left, reference=observed_right,
                delta=observed_delta, percent=percent(observed_delta, observed_right),
                delta_ci95=interval(differences), percent_ci95=interval(percentages),
                percent_resamples=len(percentages))


def summarize(bins):
    """Map arm to tree totals, then compare only trees measured on both sides."""
    bootstrap, cache = Bootstrap(), {}
    fields = sorted({key for trees in bins.values() for totals in trees.values() for key in totals})
    arms = {}
    for arm, trees in bins.items():
        arms[arm] = dict(trees=len(trees), metrics={})
        for field in fields:
            values = [totals[field] for totals in trees.values() if field in totals]
            if values:
                metric = dict(observed=sum(values), trees=len(values))
                if field in PEAK_FIELDS:
                    metric["maximum"] = max(values)
                arms[arm]["metrics"][field] = metric
    pairs = {}
    for arm, reference in PAIRS:
        left, right = bins[arm], bins[reference]
        pairs[f"{arm}/{reference}"] = metrics = {}
        for field in fields:
            common = sorted(tree for tree in left.keys() & right.keys()
                            if field in left[tree] and field in right[tree])
            if common:
                metrics[field] = estimate(tuple(left[tree][field] for tree in common),
                                          tuple(right[tree][field] for tree in common), bootstrap, cache)
    return dict(arms=arms, pairs=pairs)


def reduce_tree(rows):
    if not rows:
        return {}
    result = {}
    for field in set.intersection(*(set(row) for row in rows)):
        reducer = max if field in PEAK_FIELDS else sum
        result[field] = reducer(row[field] for row in rows)
    return result


def replay_report(runs, calibration=None):
    base = runs["A"]
    by_tree = defaultdict(list)
    cohorts = defaultdict(lambda: defaultdict(list))
    for alias, (tree, *labels) in base.labels.items():
        by_tree[tree].append(alias)
        for field, value in zip(LABELS[2:], labels):
            cohorts[f"{field}/{value}"][tree].append(alias)
        for field, value in zip(("provider", "route", "access", "fold_gate"), runs["D"].scope[alias]):
            cohorts[f"{field}/{value}"][tree].append(alias)
        for arm, run in runs.items():
            row = run.sessions[alias]
            row["sessions"] = 1
            if calibration:
                row.update(exposure.scenario(arm, labels[1], runs["D"].scope[alias][3], row, calibration))
    cohorts["all"] = by_tree
    for tree, aliases in by_tree.items():
        requests = sum(base.sessions[alias]["requests"] for alias in aliases)
        length = "short" if requests <= 5 else "long" if requests >= 30 else "mid"
        cohorts[f"length/{length}"][tree] = aliases

    overall, report = None, {}
    for cohort, trees in sorted(cohorts.items()):
        bins = {arm: {tree: reduce_tree([run.sessions[alias] for alias in aliases])
                      for tree, aliases in trees.items()} for arm, run in runs.items()}
        report[cohort] = summarize(bins)
        if cohort == "all":
            overall = bins
    # Pair the very same prefixes in every group, even when only one
    # candidate encounters a missing original or fails to dispatch.
    subsets = {key: {arm: defaultdict(Counter) for arm in runs}
               for key in ("history_uncertain", "history_compatible", "compatible_no_inferred_envelope")}
    for tree, aliases in by_tree.items():
        for alias in aliases:
            for rows in zip(*(run.traces[alias] for run in runs.values()), strict=True):
                uncertain = any(row[0] for row in rows)
                category = "history_uncertain" if uncertain else "history_compatible"
                inferred = any(row[1] for row in rows)
                for arm, (_, _, metrics) in zip(runs, rows, strict=True):
                    subsets[category][arm][tree].update(metrics)
                    if not uncertain and not inferred:
                        subsets["compatible_no_inferred_envelope"][arm][tree].update(metrics)
    report.update({key: summarize(trees) for key, trees in subsets.items()})
    return report, overall


def timing_report(root, replay):
    by_arm = defaultdict(list)
    operations = {arm: defaultdict(list) for arm in ARMS}
    first = None
    for repeat in range(1, 6):
        runs = load_group(root, "timing", repeat)
        if first is None:
            first = runs["A"]
        for arm, run in runs.items():
            full = replay[arm]
            require(all(run.identity[k] == full.identity[k] for k in ("manifest", "seed", "build", "settings")),
                    f"timing identity mismatch for {arm}")
            require(run.labels == first.labels and run.prefix_keys == first.prefix_keys,
                    "timing repeat changed selection or requests")
            require(all(labels == full.labels.get(alias) and
                        all(run.sessions[alias][field] == full.sessions[alias][field] for field in WORK_FIELDS)
                        for alias, labels in run.labels.items()), "timing subset changed source work")
            by_arm[arm].append(run.timing)
            for key, samples in run.operations.items():
                operations[arm][key].extend(samples)

    def distribution(values):
        ordered = sorted(values)
        return dict(min=ordered[0], max=ordered[-1], p50=median(ordered),
                    p95=ordered[math.ceil(.95 * len(ordered)) - 1])

    arms = {arm: {field: distribution([row[field] for row in rows]) for field in TIMING_FIELDS}
            for arm, rows in by_arm.items()}
    pairs = {}
    for arm, reference in PAIRS:
        pairs[f"{arm}/{reference}"] = fields = {}
        for field in TIMING_FIELDS:
            values = [(a[field], b[field]) for a, b in zip(by_arm[arm], by_arm[reference])]
            relatives = [percent(a - b, b) for a, b in values if b]
            fields[field] = dict(delta=distribution([a - b for a, b in values]),
                                 percent=distribution(relatives) if relatives else None,
                                 percent_repeats=len(relatives))
    return dict(repeats=5, arms=arms, pairs=pairs,
                pooled_operations={a: {k: exposure.distribution(v) for k, v in samples.items()}
                                   for a, samples in operations.items()})


USAGE_FIELDS = ("prompt_tokens", "input_tokens", "cache_read_input_tokens",
                "cache_creation_input_tokens", "output_tokens")


def live_metrics(metrics):
    accepted = metrics["accepted"]
    require(type(accepted) is bool, "invalid live outcome")
    require(not accepted or not metrics.get("stop"), "accepted live attempt also stopped")
    result = Counter(attempts=1, accepted=int(accepted), failed=int(not accepted))
    usage = obj(metrics.get("usage", {}))
    if "calls" in metrics:
        result.update(calls=integer(metrics["calls"]), attempts_with_calls=1)
    elif accepted:
        raise ValueError("accepted live attempt lacks call count")
    if "elapsed_ns" in metrics:
        result.update(elapsed_ns=integer(metrics["elapsed_ns"]), attempts_with_elapsed_ns=1)
    cache_alias = usage.get("cache_read_tokens")
    cache_input = usage.get("cache_read_input_tokens")
    if cache_alias is not None:
        integer(cache_alias)
        require(cache_input is None or cache_input == cache_alias, "conflicting live cache counters")
    for field in USAGE_FIELDS:
        value = usage.get(field)
        if field == "cache_read_input_tokens" and value is None:
            value = cache_alias
        if value is not None:
            result.update({field: integer(value), f"attempts_with_{field}": 1})
    return result


def live_totals(rows, totals):
    attempts = totals["attempts"]
    accepted = totals["accepted"]
    return dict(assigned=attempts, unstarted=2 * len(TYPES) - attempts, accepted=accepted,
                failed=totals["failed"], interrupted=totals["interrupted"],
                accepted_percent=percent(accepted, attempts),
                total_model_calls_observed=totals["calls"] if totals["attempts_with_calls"] else None,
                attempts_with_calls=totals["attempts_with_calls"],
                observed_elapsed_ns=totals["elapsed_ns"] if totals["attempts_with_elapsed_ns"] else None,
                attempts_with_elapsed_ns=totals["attempts_with_elapsed_ns"],
                observed_model_calls_per_accepted=(totals["calls"] / accepted
                                                   if accepted and totals["attempts_with_calls"] else None),
                trees=len(rows), usage={
                    field: dict(observed=totals[field] if totals[f"attempts_with_{field}"] else None,
                                attempts_observed=totals[f"attempts_with_{field}"])
                    for field in USAGE_FIELDS
                })


def paired_live(by_arm):
    report = {}
    for arm, reference in PAIRS:
        left, right = by_arm[arm], by_arm[reference]
        keys = left.keys() & right.keys()
        trees = sorted({task for task, _ in keys})
        report[f"{arm}/{reference}"] = result = dict(trees=len(trees), pairs=len(keys))
        if not trees:
            continue
        clusters = [
            {task: sum_counts([rows[key] for key in keys if key[0] == task]) for task in trees}
            for rows in (left, right)
        ]
        bootstrap, cache = Bootstrap(), {}
        fields = ("accepted", "failed", "interrupted", "attempts_with_calls", *USAGE_FIELDS)
        for field in fields:
            if field in USAGE_FIELDS:
                measured = [task for task in trees if all(
                    rows[task][f"attempts_with_{field}"] == rows[task]["attempts"] for rows in clusters)]
            else:
                measured = trees
            if measured:
                a, b = (tuple(side[task][field] for task in measured) for side in clusters)
                result[field] = estimate(a, b, bootstrap, cache)
        # A missing call count leaves this paired estimate unidentified for that tree.
        measured = [task for task in trees if all(
            rows[task]["attempts_with_calls"] == rows[task]["attempts"] for rows in clusters)]
        if measured:
            calls, accepted = [[tuple(side[task][field] for task in measured) for side in clusters]
                               for field in ("calls", "accepted")]
            result["calls"] = estimate(*calls, bootstrap, cache)
            left_calls, right_calls = map(bootstrap.sums, calls)
            left_accepts, right_accepts = map(bootstrap.sums, accepted)
            samples = [(a / n, b / m) for a, b, n, m in
                       zip(left_calls, right_calls, left_accepts, right_accepts) if n and m]
            la, ra = map(sum, accepted)
            lhs = sum(calls[0]) / la if la else None
            rhs = sum(calls[1]) / ra if ra else None
            delta = lhs - rhs if lhs is not None and rhs is not None else None
            relative = [percent(a - b, b) for a, b in samples if b]
            result["model_calls_per_accepted"] = dict(
                trees=len(measured), observed=lhs, reference=rhs, delta=delta,
                percent=percent(delta, rhs) if delta is not None else None,
                delta_ci95=interval([a - b for a, b in samples]), percent_ci95=interval(relative),
                delta_resamples=len(samples), percent_resamples=len(relative))
    return report


def sum_counts(rows):
    totals = Counter()
    for row in rows:
        totals.update(row)
    return totals


def live_report(root):
    from live import order, PROTOCOL

    expected = {key: (index, task["kind"], arm)
                for index, (key, task, arm) in enumerate(order([{"kind": kind} for kind in TYPES]))}
    files = {f.stem for suffix in ("json", "started") for f in root.glob(f"*.{suffix}")}
    require(root.is_dir() and files and files <= expected.keys(), "invalid or empty live directory")
    by_arm = {arm: {} for arm in ARMS}
    protocol, builds = None, {}
    for key in sorted(files):
        index, task, arm = expected[key]
        receipt_path, started_path = root / f"{key}.json", root / f"{key}.started"
        receipt = read_json(receipt_path) if receipt_path.exists() else None
        started = read_json(started_path) if started_path.exists() else None
        identity = obj(receipt["identity"]) if receipt is not None else started
        require(started is None or identity == started, "live attempt identity differs from receipt")
        require(identity["protocol"] == PROTOCOL and integer(identity["index"]) == index and
                identity["arm"] == arm and identity["task"] == task and identity["subscription"] is True,
                "invalid live attempt identity")
        require(all(DIGEST.fullmatch(identity[k]) for k in ("cases", "build")), "invalid live digest")
        live_protocol = (identity["cases"], identity["effort"], identity["model"], integer(identity["limit"]))
        if protocol is None:
            protocol = live_protocol
        require(protocol == live_protocol, "mixed live trial protocols")
        require(builds.setdefault("base" if arm == "A" else "probe", identity["build"]) ==
                identity["build"], "mixed live builds")
        attempt = int(key.split("-")[1])
        if receipt is not None:
            metrics = obj(receipt["metrics"])
            require(metrics.get("arm", arm) == arm and metrics.get("kind", task) == task,
                    "live metrics and identity differ")
            result = live_metrics(metrics)
        else:
            result = Counter(attempts=1, failed=1, interrupted=1)
        by_arm[arm][task, attempt] = result
    return dict(scope="short_diagnostics", p1="not_measured", arms={
        arm: live_totals({key[0] for key in rows}, sum_counts(rows.values()))
        for arm, rows in by_arm.items()
    }, pairs=paired_live(by_arm))


CAMPAIGN_COHORT = ("dataset_id", "task_type", "split", "role", "provider", "requested_model",
                   "actual_model", "effort", "host_class", "protocol_version", "route", "lane")


def campaign_report(run, *, final=False):
    report = run.report(final=final)
    rows = report["assignments"]
    groups = defaultdict(list)
    for pair in report["pairs"]:
        identity = rows[pair["assignment"]]["assignment"]
        labels = tuple(identity[key] for key in CAMPAIGN_COHORT)
        groups[(pair["arm"], pair["reference"], *labels)].append(pair)
    bootstrap, cache = Bootstrap(), {}
    cohorts = []
    for (arm, reference, *labels), pairs in sorted(groups.items()):
        measured = [pair for pair in pairs if pair["paired"]]
        by_tree = defaultdict(list)
        for pair in measured:
            by_tree[pair["tree_alias"]].append(pair)
        fields = {
            ("accepted",): lambda row: int(row["task_accepted"]),
            **{("usage", field): lambda row, field=field: row["metrics"]["usage"][field]
               for field in campaign.USAGE_FIELDS},
        }
        scalar_metrics = {key for pair in measured for side in ("assignment", "reference_assignment")
                          for key, value in rows[pair[side]]["metrics"].items()
                          if key != "accepted" and type(value) in (int, float)}
        fields.update({(key,): lambda row, key=key: row["metrics"].get(key) for key in scalar_metrics})
        metrics = {}
        for field, value_of in sorted(fields.items()):
            totals = []
            for tree_pairs in by_tree.values():
                readings = [(value_of(rows[p["assignment"]]), value_of(rows[p["reference_assignment"]]))
                            for p in tree_pairs]
                if all(type(left) in (int, float) and type(right) in (int, float)
                       for left, right in readings):
                    totals.append(tuple(map(sum, zip(*readings))))
            metrics[".".join(field)] = (estimate(*map(tuple, zip(*totals)), bootstrap, cache)
                                        if totals else None)
        cohorts.append(dict(arm=arm, reference=reference, cohort=dict(zip(CAMPAIGN_COHORT, labels)),
                            planned=len(pairs), paired=len(measured), trees=len(by_tree), metrics=metrics))
    report["paired_cohorts"] = cohorts
    return report


ADVERSE_FIELDS = {
    "history_tokens", "history_bytes", "tool_bytes", "warm_delta_bytes", "cold_prefix_bytes",
    "peak_tokens", "peak_bytes", "errors", "partial", "elapsed_ns", "prepare_ns", "tool_gate_errors",
    "tool_output_mismatches", "forced_calls", "artifact_bytes",
}


def write_pairs(path, bins):
    with path.open("x", newline="", encoding="utf8") as stream:
        writer = csv.writer(stream)
        writer.writerow(("comparison", "tree_alias", "metric", "observed", "reference",
                         "delta", "percent", "adverse_rank"))
        for arm, reference in PAIRS:
            left, right = bins[arm], bins[reference]
            trees = sorted(left.keys() & right.keys())
            fields = sorted({k for tree in trees for k in left[tree].keys() & right[tree].keys()})
            for field in fields:
                values = [(tree, left[tree][field], right[tree][field]) for tree in trees
                          if field in left[tree] and field in right[tree]]
                rank = {}
                if field in ADVERSE_FIELDS:
                    worst = sorted((v for v in values if v[1] > v[2]), key=lambda v: (v[2] - v[1], v[0]))
                    rank = {v[0]: i for i, v in enumerate(worst[:10], 1)}
                for tree, a, b in values:
                    writer.writerow((f"{arm}/{reference}", tree, field, a, b, a - b, percent(a - b, b),
                                     rank.get(tree)))


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runs", type=Path)
    parser.add_argument("--timing", type=Path)
    parser.add_argument("--wire", type=Path, help="one complete cleaned A/A0/B/C/D daemon evidence directory")
    parser.add_argument("--live", type=Path, help="legacy short diagnostics")
    parser.add_argument("--campaign", type=Path, help="private campaign directory")
    parser.add_argument("--run-id", help="independently recorded campaign run ID")
    parser.add_argument("--final", action="store_true", help="require all planned campaign evidence")
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    if not (args.runs or args.campaign):
        parser.error("--runs or --campaign is required")
    if (args.timing or args.wire) and not args.runs:
        parser.error("--timing and --wire require --runs")
    if bool(args.campaign) != bool(args.run_id) or args.final and not args.campaign:
        parser.error("--campaign and --run-id are required together and for --final")
    try:
        out = safe_output(args.out)
        require(not any(out.iterdir()), "output directory must be empty")
        report = dict(schema=2, replay_schema=SCHEMA if args.runs else None,
                      bootstrap=dict(unit="tree", seed=SEED, resamples=RESAMPLES, confidence=0.95),
                      replay=None, timing=None, live=live_report(args.live) if args.live else None)
        if args.runs:
            runs = load_group(args.runs, "all", 1)
            calibration = None
            if args.wire:
                import wire
                calibration = exposure.calibrate(wire.aggregate(args.wire))
            cohorts, bins = replay_report(runs, calibration)
            report["compatibility"] = dict(identity_parity=True, paired_request_keys=True,
                                           ordered_tool_inputs=True, source_work_parity=True,
                                           a_a0_prefix_hash_parity=True)
            report["replay"] = dict(
                cohorts=cohorts, tree_peak_metrics=sorted(PEAK_FIELDS),
                tools={a: r.by_tool for a, r in runs.items()},
                calibration_schema_bytes=calibration,
                operations={a: {k: exposure.distribution(v) for k, v in r.operations.items()}
                            for a, r in runs.items()},
                history_uncertain_selection="union_of_arms",
                route_and_profile="fixed_snapshot_scenario_without_historical_timeline")
            if args.timing:
                report["timing"] = timing_report(args.timing, runs)

        if args.campaign:
            run = campaign.open_campaign(args.campaign, args.run_id, verify_attempts=False)
            report["campaign"] = campaign_report(run, final=args.final)
        if args.runs:
            write_pairs(out / "paired_results.csv", bins)
        dump(out / "comparison.json", report)
        if args.final and report["campaign"]["status"] != "pass":
            parser.exit(1, "compare: final campaign is incomplete or invalid\n")
    except OSError:
        parser.exit(1, "compare: could not read inputs or write private output\n")
    except (KeyError, TypeError, OverflowError, UnicodeError, AttributeError):
        parser.exit(1, "compare: malformed measurement input\n")
    except ValueError as exc:
        parser.exit(1, f"compare: {exc}\n")


if __name__ == "__main__":
    main()
