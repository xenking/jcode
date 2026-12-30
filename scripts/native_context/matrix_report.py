"""Pair v9 replay on shared requests, then aggregate by whole execution tree."""

from collections import Counter, defaultdict
from contextlib import contextmanager
import csv
from dataclasses import dataclass
from itertools import groupby, product
import json
import os
from pathlib import Path
import tempfile

import compare
import exposure
from matrix import (
    ARMS, P2_FIELDS, RANKING, REPLAY_UNAVAILABLE_FIELDS, VERSION, Arm, atomic_json,
    complete_run, parity_inputs, run_path, verify_builds, verify_inputs,
)
from runner import LABELS, require

REPLAY_SCOPE = "offline_replay"
UNAVAILABLE = "unavailable_on_replay"
REPLAY_ACTIVATION = {"S": UNAVAILABLE, "K": UNAVAILABLE}
REPLAY_FIELDS = {
    "scope": REPLAY_SCOPE, "semantic_activation": UNAVAILABLE, "cold_activation": UNAVAILABLE,
}
REPLAY_COLUMNS = tuple(REPLAY_FIELDS)
OBSERVED_P2_FIELDS = tuple(field for field in P2_FIELDS if field not in REPLAY_UNAVAILABLE_FIELDS)

REPORT_FIELDS = (
    "requests", "source_tool_results", "history_bytes", "history_tokens", "tool_bytes",
    "warm_delta_bytes", "cold_prefix_bytes", "peak_tokens", "peak_bytes", "errors", "partial",
    "verified_originals", "missing_originals", "unknown_originals", "inherited_responses",
    "omitted_responses", "uncertain_history_requests", "tool_offers", "digests", "fold_offers",
    "folds", "forced_calls", "forced_request_bytes", "forced_request_tokens", "projected_requests",
    "restores", "restored_bytes", "load_ns", "prepare_ns", "replay_ns", "elapsed_ns",
    "write_ns", "digest_write_ns", "search_ns", "restore_ns", "fold_ns", *OBSERVED_P2_FIELDS,
)
TIER_FIELDS = (
    "requests", "history_bytes", "history_tokens", "tool_bytes", "warm_delta_bytes", "errors",
    "partial", "intent_seen", "intent_unavailable", "rank_eligible", "rank_applied",
    "forced_calls", "folds", "projected_requests",
)
TREE_FIELDS = ("requests", "history_tokens", "history_bytes", "errors", "partial", *OBSERVED_P2_FIELDS)



@dataclass(frozen=True)
class Pair:
    observed: str
    reference: str
    effect: str
    components: tuple = ()

    @property
    def name(self):
        prefix = "interaction:" if self.components else ""
        return f"{prefix}{self.observed}/{self.reference}"

    @property
    def arms(self):
        return (self.observed, self.reference, *self.components)

    def metrics(self, trees, tree, field):
        observed, reference = (trees[arm][tree][field] for arm in self.arms[:2])
        if not self.components:
            return observed, reference
        semantic, cold = (trees[arm][tree][field] for arm in self.components)
        return observed - reference, (semantic - reference) + (cold - reference)


def mechanism_changes(observed, reference):
    a, b = ARMS[observed], ARMS[reference]
    return "".join(key for key, attr in (("R", "rank"), ("S", "semantic"), ("K", "cold"))
                   if getattr(a, attr) != getattr(b, attr))


def comparison_pairs():
    pairs = {}

    def add(observed, reference, effect=None, components=()):
        if effect is None:
            effect = mechanism_changes(observed, reference)
        pair = Pair(observed, reference, effect, components)
        pairs[pair.name] = pair

    for arm, reference in (("A0", "A"), ("B", "A0"), ("C", "B"), ("C", "A"), ("D", "C"), ("D", "A")):
        add(arm, reference, "control" if arm == "A0" else "mode")
    for mode, semantic, cold in product(("C", "D"), (False, True), (False, True)):
        if mode == "C" and cold:
            continue
        for rank, reference in (("L", "0"), ("Q", "0"), ("H", "0"), ("Q", "L"), ("H", "L"), ("H", "Q")):
            add(Arm(mode, rank, semantic, cold).name, Arm(mode, reference, semantic, cold).name)
    add("B-S", "B")
    for mode, rank in product(("C", "D"), RANKING):
        add(Arm(mode, rank, True).name, Arm(mode, rank).name)
        if mode == "D":
            cold = Arm(mode, rank, cold=True).name
            semantic = Arm(mode, rank, semantic=True).name
            both = Arm(mode, rank, True, True).name
            base = Arm(mode, rank).name
            add(both, cold)
            add(both, semantic)
            add(cold, base)
            add(both, base)
            add(both, base, "SK", (semantic, cold))
    add("D-H-S-K", "A")
    for reference, arm in ARMS.items():
        if arm.base in ("B", "C", "D") and arm.rank in ("0", "L"):
            add("D-H-S-K", reference)
    return tuple(pairs.values())


PAIRS = comparison_pairs()


def distribution(values, *, points=False):
    result = exposure.distribution(values)
    if points or len(values) <= 5:
        result["points"] = list(values)
    return result


def timing_summary(timing):
    measurements = {index: measurements for index, measurements in timing.items() if index > 0}
    arms, pairs = {}, {}
    for arm in ARMS:
        rows = [(index, group[arm]) for index, group in measurements.items() if arm in group]
        arms[arm] = dict(
            cycles=[index for index, _ in rows],
            load_before=[row["process"]["load_before"] for _, row in rows],
            load_after=[row["process"]["load_after"] for _, row in rows],
            process={k: distribution([row["process"][k] for _, row in rows], points=True)
                     for k in compare.TIMING_FIELDS},
            operations={key: distribution([value for _, row in rows for value in row["operations"].get(key, ())])
                        for key in sorted({key for _, row in rows for key in row["operations"]})},
        )
    for pair in PAIRS:
        rows = [(index, group) for index, group in measurements.items() if all(arm in group for arm in pair.arms)]
        deltas = {}
        for key in compare.TIMING_FIELDS:
            values = []
            for _, group in rows:
                lhs, rhs = (group[a]["process"][key] for a in pair.arms[:2])
                if pair.components:
                    lhs, rhs = lhs - rhs, sum(group[a]["process"][key] - rhs for a in pair.components)
                values.append((lhs, rhs))
            deltas[key] = dict(delta=distribution([a - b for a, b in values], points=True))
            if not pair.components:
                deltas[key]["percent"] = distribution([compare.percent(a - b, b) for a, b in values if b],
                                                        points=True)
        pairs[pair.name] = dict(cycles=[index for index, _ in rows], metrics=deltas,
                                intervention_activation=REPLAY_ACTIVATION)
    hosts = {json.dumps(row["process"]["host"], sort_keys=True)
             for group in timing.values() for row in group.values() if "host" in row["process"]}
    return dict(
        warmup=sorted(timing.get(0, {})), arms=arms, pairs=pairs,
        hosts=[json.loads(host) for host in sorted(hosts)],
        process_lifetime="new process per arm and cycle, including model startup when invoked",
        p95="nearest rank",
    )


@contextmanager
def csv_output(path, fields):
    fd, temporary = tempfile.mkstemp(prefix=f".{path.name}-", dir=path.parent)
    try:
        with os.fdopen(fd, "w", encoding="utf8", newline="") as stream:
            writer = csv.DictWriter(stream, fieldnames=fields)
            writer.writeheader()
            yield writer
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, path)
    finally:
        Path(temporary).unlink(missing_ok=True)


def cohorts_for(result, fold_scope):
    groups = defaultdict(lambda: defaultdict(list))
    for alias, row in result.rows.items():
        tree = row["tree"]
        groups["all"][tree].append(alias)
        for field in LABELS[2:]:
            groups[f"{field}/{row[field]}"][tree].append(alias)
        for field, value in zip(("provider", "route", "access"), result.scopes[alias][:3], strict=True):
            groups[f"{field}/{value}"][tree].append(alias)
        if fold_scope:
            groups[f"fold_gate/{fold_scope[alias][-1]}"][tree].append(alias)
    for tree, aliases in groups["all"].items():
        count = sum(result.sessions[a]["requests"] for a in aliases)
        length = "short" if count <= 5 else "long" if count >= 30 else "mid"
        groups[f"length/{length}"][tree].extend(aliases)
    return groups


def metric_bins(aliases, pair, runs):
    return {arm: {tree: compare.reduce_tree([runs[arm].sessions[a] for a in members])
                  for tree, members in aliases.items()} for arm in pair.arms}


def prefix_bins(aliases, pair, runs):
    bins = {"history_compatible": {arm: {} for arm in pair.arms},
            "compatible_no_inferred_envelope": {arm: {} for arm in pair.arms}}
    for tree, members in aliases.items():
        for alias in members:
            for samples in zip(*(runs[arm].traces.get(alias, ()) for arm in pair.arms), strict=True):
                if any(uncertain for uncertain, _, _ in samples):
                    continue
                inferred = any(inferred for _, inferred, _ in samples)
                for arm, (_, _, metrics) in zip(pair.arms, samples, strict=True):
                    bins["history_compatible"][arm].setdefault(tree, Counter()).update(metrics)
                    if not inferred:
                        bins["compatible_no_inferred_envelope"][arm].setdefault(tree, Counter()).update(metrics)
    return bins


def supported_cold_aliases(pair, runs, members):
    cold_scopes = [runs[name].scopes for name in pair.arms if ARMS[name].cold]
    return [alias for alias in members if all(scope[alias][-1] == "plaintext_probe" for scope in cold_scopes)]


def estimate(left, right, bootstrap, cache, interaction):
    if len(set(left)) == len(set(right)) == 1:
        delta = (left[0] - right[0]) * len(left)
        value = None if interaction else compare.percent(delta, sum(right))
        samples = compare.RESAMPLES if value is not None else 0
        return dict(trees=len(left), observed=sum(left), reference=sum(right),
                    delta=delta, percent=value, delta_ci95=[delta, delta],
                    percent_ci95=None if value is None else [value, value], percent_resamples=samples)
    if interaction:
        effects = tuple(a - b for a, b in zip(left, right, strict=True))
        if effects not in cache:
            cache[effects] = bootstrap.sums(effects)
        return dict(trees=len(left), observed=sum(left), reference=sum(right), delta=sum(effects), percent=None,
                    delta_ci95=compare.interval(cache[effects]), percent_ci95=None, percent_resamples=0)
    return compare.estimate(left, right, bootstrap, cache)


def write_estimates(writer, key, pair, cohort, subset, bins, fields, bootstrap, cache):
    trees = sorted(set.intersection(*(set(group) for group in bins.values())))
    for field in fields:
        shared = [tree for tree in trees if all(field in group[tree] for group in bins.values())]
        if not shared:
            continue
        values = [pair.metrics(bins, tree, field) for tree in shared]
        left, right = zip(*values, strict=True)
        result = estimate(left, right, bootstrap, cache, bool(pair.components))
        for name in ("delta_ci95", "percent_ci95"):
            lo, hi = result.pop(name) or (None, None)
            result[f"{name}_lo"], result[f"{name}_hi"] = lo, hi
        statistic = "sum_of_tree_peaks" if field in compare.PEAK_FIELDS else "total"
        writer.writerow(dict(**key, **REPLAY_FIELDS, pair=pair.name, effect=pair.effect, cohort=cohort, subset=subset,
                             metric=field, statistic=statistic, **result))
    return len(trees)


def analyze_pair(writers, key, pair, runs, cohorts):
    metrics, per_tree, exclusions = writers
    if not all(name in runs for name in pair.arms):
        exclusions.writerow(dict(**key, scope="pair", item=pair.name, reason="missing_run", count=1))
        return dict(status="missing", intervention_activation=REPLAY_ACTIVATION)
    bootstrap, cache = compare.Bootstrap(), {}
    activated = {}
    unsupported = 0
    all_members = cohorts["all"]
    prefixes = prefix_bins(all_members, pair, runs)
    compatible = {}
    for subset, bins in prefixes.items():
        fields = (*compare.PREFIX_FIELDS, "requests", "warm_delta_bytes", "cold_prefix_bytes")
        compatible[subset] = write_estimates(metrics, key, pair, "all", subset, bins, fields, bootstrap, cache)
    check_rank = "R" in pair.effect
    for cohort, members in cohorts.items():
        fields = REPORT_FIELDS if cohort == "all" else TIER_FIELDS
        bins = metric_bins(members, pair, runs)
        write_estimates(metrics, key, pair, cohort, "assigned", bins, fields, bootstrap, cache)
        if cohort == "all" and len(members) <= 20:
            for tree, aliases in members.items():
                for field in TREE_FIELDS:
                    if all(field in group[tree] for group in bins.values()):
                        left, right = pair.metrics(bins, tree, field)
                        per_tree.writerow(dict(**key, **REPLAY_FIELDS, pair=pair.name, tree=tree, sessions=len(aliases),
                                                 metric=field, observed=left, reference=right, delta=left - right))
        if check_rank:
            selected = {tree: aliases for tree, aliases in members.items()
                        if any(runs[arm].sessions[alias]["rank_applied"]
                               for arm in pair.arms for alias in aliases)}
            count = write_estimates(metrics, key, pair, cohort, "activated_R",
                                    metric_bins(selected, pair, runs), fields, bootstrap, cache)
            if cohort == "all":
                activated["activated_R"] = count
        if "K" in pair.effect and cohort == "all":
            eligible = {t: supported_cold_aliases(pair, runs, aliases) for t, aliases in members.items()}
            unsupported = sum(len(members[t]) - len(permitted) for t, permitted in eligible.items())
            supported = {t: aliases for t, aliases in eligible.items() if aliases}
            write_estimates(metrics, key, pair, cohort, "cold_supported_route",
                            metric_bins(supported, pair, runs), fields, bootstrap, cache)
    if unsupported:
        exclusions.writerow(dict(**key, scope="pair", item=pair.name, reason="unsupported_cold_route",
                                  count=unsupported))
    if check_rank and not any(activated.values()):
        exclusions.writerow(dict(**key, scope="pair", item=pair.name, reason="no_rank_activation", count=len(all_members)))
    return dict(status="paired", assigned_trees=len(all_members), activated_trees=dict(activated),
                unsupported_cold_sessions=unsupported, compatible_trees=compatible,
                intervention_activation=REPLAY_ACTIVATION)


COVERAGE_FIELDS = (
    "slot", "split", "index", "arm", "status", "sessions", "trees", "main", "worker", "requests",
    "compatible_requests", "compatible_without_inference", "partial", "errors", "digests", "folds",
    "forced_calls", "projected_requests", "rank_activated_trees", "semantic_activated_trees",
    "cold_activated_trees", "semantic_calls", "cold_calls", *OBSERVED_P2_FIELDS, *REPLAY_COLUMNS,
)
PAIR_FIELDS = (
    "split", "index", "pair", "effect", "cohort", "subset", "metric", "statistic", "trees",
    "observed", "reference", "delta", "percent", "delta_ci95_lo", "delta_ci95_hi",
    "percent_ci95_lo", "percent_ci95_hi", "percent_resamples", *REPLAY_COLUMNS,
)
EXCLUSION_FIELDS = ("split", "index", "scope", "item", "reason", "count")
TREE_RESULT_FIELDS = ("split", "index", "pair", "tree", "sessions", "metric", "observed", "reference", "delta",
                      *REPLAY_COLUMNS)


def coverage(slot, row):
    values = Counter()
    activated = set()
    for alias, result in row.rows.items():
        tree = result["tree"]
        values[result["role"]] += 1
        values["compatible_requests"] += sum(not u for u, _, _ in row.traces.get(alias, []))
        values["compatible_without_inference"] += sum(not u and not i for u, i, _ in row.traces.get(alias, []))
        if row.sessions[alias]["rank_applied"]:
            activated.add(tree)
    result = dict(**slot, status="complete", **REPLAY_FIELDS, sessions=len(row.rows),
                  trees=len({r["tree"] for r in row.rows.values()}), **values)
    result["rank_activated_trees"] = len(activated)
    for metric in ("requests", "partial", "errors", "digests", "folds", "forced_calls",
                   "projected_requests", *OBSERVED_P2_FIELDS):
        result[metric] = sum(s.get(metric, 0) for s in row.sessions.values())
    result.update(dict.fromkeys((*REPLAY_UNAVAILABLE_FIELDS, "semantic_activated_trees",
                                 "cold_activated_trees"), UNAVAILABLE))
    return result


def report_inputs(plan, exclusions):
    samples, valid = {}, True
    try:
        verify_builds(plan)
    except (OSError, ValueError, TypeError, KeyError):
        valid = False
        exclusions.writerow(dict(scope="plan", item="builds", reason="probe_or_scorer_identity_mismatch", count=1))
    try:
        _, _, samples = verify_inputs(plan)
    except (OSError, ValueError, TypeError, KeyError):
        valid = False
        exclusions.writerow(dict(scope="plan", item="inputs", reason="manifest_or_settings_mismatch", count=1))
    return samples, valid


def read_group(out, plan, slots, samples, coverage_writer, exclusions):
    runs, omissions, issues = {}, [], Counter()
    for slot in slots:
        path = run_path(out, slot)
        arm, split, index = (slot[k] for k in ("arm", "split", "index"))
        if (path / "summary.json").exists() or (path / "summary.json").is_symlink():
            try:
                result = complete_run(out, plan, slot, samples.get(split))
            except (OSError, ValueError, TypeError, KeyError):
                status = "invalid"
            else:
                runs[arm] = result
                coverage_writer.writerow(coverage(slot, result))
                issues.update(i for row in result.rows.values() for i in row["issues"])
                continue
        else:
            status = "interrupted" if path.exists() else "missing"
        omissions.append(dict(**slot, status=status))
        coverage_writer.writerow(dict(**omissions[-1], **REPLAY_FIELDS))
        exclusions.writerow(dict(split=split, index=index, scope="slot", item=arm, reason=status, count=1))
    for issue, count in sorted(issues.items()):
        exclusions.writerow(dict(split=slots[0]["split"], index=slots[0]["index"],
                                  scope="session_issue", item=issue, reason="reported_by_probe", count=count))
    return runs, omissions


def report(out, plan, *, final=False):
    timing, comparisons, pending = {}, {}, []
    plans = groupby(plan["slots"], key=lambda s: (s["split"], s["index"]))
    all_sources = None
    with (
        csv_output(out / "coverage.csv", COVERAGE_FIELDS) as assignments,
        csv_output(out / "paired_results.csv", PAIR_FIELDS) as metrics,
        csv_output(out / "tree_results.csv", TREE_RESULT_FIELDS) as per_tree,
        csv_output(out / "exclusions.csv", EXCLUSION_FIELDS) as exclusions,
    ):
        samples, valid = report_inputs(plan, exclusions)
        for (split, index), group in plans:
            slots = list(group)
            key = dict(split=split, index=index)
            runs, omissions = read_group(out, plan, slots, samples, assignments, exclusions)
            pending.extend(omissions)
            first = next(iter(runs.values()), None)
            if first is not None:
                sources = parity_inputs(first)
                if split == "all":
                    all_sources = sources
                elif all_sources is not None and not sources.items() <= all_sources.items():
                    valid = False
                    exclusions.writerow(dict(**key, scope="group", item=split,
                                              reason="subset_source_parity_mismatch", count=1))
            if split == "timing":
                timing[index] = {
                    arm: dict(process=run.timing, operations=dict(
                        run.operations, **{field: [row[field] for row in run.sessions.values() if field in row]
                                           for field in ("queue_ns", "scoring_ns", "search_ns", "restore_ns")}))
                    for arm, run in runs.items()
                }
            else:
                groups = cohorts_for(first, runs["D"].scopes if "D" in runs else None) if first else {}
                comparisons[split] = {
                    pair.name: analyze_pair((metrics, per_tree, exclusions), key, pair, runs, groups)
                    for pair in PAIRS if set(pair.arms) <= plan["settings"].keys()
                }
        if "timing" in plan["splits"] and (not plan["warmup"] or plan["repeat"] < 5):
            valid = False
            exclusions.writerow(dict(scope="plan", item="timing", reason="requires_warmup_and_five_cycles", count=1))
    complete = valid and not pending
    report = dict(schema=VERSION, status="COMPLETE" if complete else "PARTIAL", scope=REPLAY_SCOPE,
                  experiment="off_control" if plan["off_control"] else "matrix",
                  arms=list(plan["settings"]),
                  planned_splits=plan["splits"], planned_slots=len(plan["slots"]),
                  completed_slots=len(plan["slots"]) - len(pending), pending_slots=pending,
                  next_slot=pending[0]["slot"] if pending else None,
                  builds={key: spec["sha256"] for key, spec in plan["builds"].items()},
                  scorer=dict(device=plan["scorer"]["device"], timeout_ms=plan["scorer"]["timeout_ms"],
                              weights_sha256=(plan["scorer"]["assets"] or {}).get("sha256")),
                  bootstrap=dict(unit="execution_tree", seed=compare.SEED, resamples=compare.RESAMPLES),
                  timing=timing_summary(timing) if timing else None, comparisons=comparisons,
                  statistical_note="Intervals are pointwise. The report does not select a holdout winner.",
                  activation_note="Rank-activated trees contain an applied rank in a paired arm.",
                  intervention_activation=REPLAY_ACTIVATION,
                  unobserved_interventions={
                      "S": "Fixed history issues no new semantic queries. Assess S in separate real wire campaigns.",
                      "K": "Fixed history issues no new cold-resume requests. Assess K in separate real wire campaigns.",
                  },
                  fold_note="Forced folds follow the replay probe cadence. They are simulated actions.",
                  exclusions_file="exclusions.csv", coverage_file="coverage.csv", pairs_file="paired_results.csv",
                  small_cohort_file="tree_results.csv")
    atomic_json(out / "matrix.json", report)
    print(json.dumps({k: report[k] for k in ("status", "completed_slots", "planned_slots", "next_slot")}), flush=True)
    require(not final or complete, "final report has incomplete coverage, timing, inputs, or build evidence")
