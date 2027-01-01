#!/usr/bin/env python3
"""Issue and validate a private, resumable native-context campaign."""

import argparse
from collections import Counter, defaultdict
import hashlib
from itertools import combinations
import json
import math
import os
from pathlib import Path
import tempfile
import time

import p1_proof
from runner import require, safe_output


PLAN_SCHEMA_VERSION = 1
PLAN = "plan.json"
ATTEMPTS = "attempts"
LABELS = ("dataset_id", "tree_alias", "case", "task_type", "checkpoint", "split", "role",
          "provider", "requested_model", "actual_model", "effort", "host_class", "arm", "route",
          "lane", "evidence_mode")
IDENTITY = ("build", "requested_model", "actual_model", "provider", "route", "effort",
            "host_class", "protocol_version")
PAIR_FIELDS = tuple(k for k in LABELS if k not in {"arm", "evidence_mode"}) + (
    "repetition", "seed", "budget", "protocol_version")
EVIDENCE_MODES = {"task_only", "p1_required", "p1_observe", "unsupported"}
TERMINAL = {"accepted", "failed", "timeout", "interrupted", "invalid", "unsupported"}
COMPARABLE_OUTCOMES = TERMINAL - {"invalid", "unsupported"}
USAGE_FIELDS = ("prompt_tokens", "input_tokens", "cache_read_input_tokens",
                "cache_creation_input_tokens", "output_tokens")
STAGES = ("start", "terminal")


def encode(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"), allow_nan=False).encode()


def checksum(value):
    return hashlib.sha256(encode(value)).hexdigest()


def unique_object(items):
    result = dict(items)
    require(len(result) == len(items), "duplicate JSON key")
    return result


def read_object(path):
    require(path.is_file() and not path.is_symlink() and not path.stat().st_mode & 0o077,
            "campaign files require owner-only permissions")
    value = json.loads(path.read_bytes(), object_pairs_hook=unique_object)
    require(isinstance(value, dict), "campaign file must contain a JSON object")
    return value


def sync_directory(directory):
    fd = os.open(directory, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def publish(path, record):
    """Publish a complete immutable record. Return False if another writer won."""
    with tempfile.NamedTemporaryFile(dir=path.parent, prefix=".pending-", delete=False) as temp:
        name = Path(temp.name)
        try:
            temp.write(encode(record) + b"\n")
            temp.flush()
            os.fchmod(temp.fileno(), 0o400)
            os.fsync(temp.fileno())
            try:
                os.link(name, path)
            except FileExistsError:
                return False
            sync_directory(path.parent)
            return True
        finally:
            name.unlink()


def pair_key(assignment):
    return checksum({key: assignment[key] for key in PAIR_FIELDS})


def validate_plan(plan):
    require(set(plan) == {"schema", "assignments"} and
            type(plan["schema"]) is int and plan["schema"] == PLAN_SCHEMA_VERSION,
            "unsupported campaign plan schema")
    rows = plan["assignments"]
    require(isinstance(rows, list) and rows, "empty campaign plan")
    seen, builds = set(), {}
    for row in rows:
        require(isinstance(row, dict) and all(p1_proof.identifier(row.get(k)) for k in LABELS),
                "missing campaign assignment label")
        require(row["evidence_mode"] in EVIDENCE_MODES and p1_proof.digest(row.get("build")) and
                p1_proof.count(row.get("repetition"), 1) and type(row.get("seed")) is int and
                p1_proof.count(row.get("protocol_version"), 1) and
                isinstance(row.get("budget"), dict) and row["budget"],
                "invalid campaign assignment")
        expected = set(LABELS) | {"repetition", "seed", "budget", "build", "protocol_version"}
        if row["evidence_mode"] in {"p1_required", "p1_observe"}:
            expected.add("fixture")
            fixture = row.get("fixture")
            require(isinstance(fixture, dict) and
                    set(fixture) == {"source_sha256", "fact_sha256"} and
                    all(p1_proof.digest(digest) for digest in fixture.values()), "invalid P1 fixture")
        require(set(row) == expected, "unexpected assignment field")
        key = (pair_key(row), row["arm"])
        require(key not in seen, "duplicate assignment for pair and arm")
        seen.add(key)
        build_key = tuple(row[field] for field in ("dataset_id", "lane", "protocol_version", "arm"))
        require(builds.setdefault(build_key, row["build"]) == row["build"],
                "assigned arm changed builds within a campaign lane")


def issue(root, assignments):
    """Issue an ordered plan outside Git. An identical issue safely opens the existing run."""
    root = safe_output(Path(root))
    plan = dict(schema=PLAN_SCHEMA_VERSION, assignments=list(assignments))
    validate_plan(plan)
    run_id = checksum(plan)
    attempts = root / ATTEMPTS
    attempts.mkdir(mode=0o700, exist_ok=True)
    require(attempts.is_dir() and not attempts.is_symlink() and not attempts.stat().st_mode & 0o077,
            "attempt directory requires owner-only permissions")
    publish(root / PLAN, dict(run_id=run_id, plan=plan))
    return open_campaign(root, run_id)


def open_campaign(root, expected_run_id, *, verify_attempts=True):
    """Resume the pinned plan. Reports can inspect damaged attempts without permitting execution."""
    root = Path(root).resolve(strict=True)
    require(root.is_dir() and not root.stat().st_mode & 0o077, "campaign directory must be private")
    attempts = root / ATTEMPTS
    require(attempts.is_dir() and not attempts.is_symlink() and not attempts.stat().st_mode & 0o077,
            "attempt directory requires owner-only permissions")
    record = read_object(root / PLAN)
    require(set(record) == {"run_id", "plan"} and p1_proof.digest(expected_run_id) and
            record["run_id"] == expected_run_id and checksum(record["plan"]) == expected_run_id,
            "campaign run ID or plan checksum changed")
    plan = record["plan"]
    require(isinstance(plan, dict), "malformed campaign plan")
    validate_plan(plan)
    campaign = Campaign(root, expected_run_id, plan, verify_attempts)
    if verify_attempts:
        require(not campaign.unexpected_files(), "unexpected campaign attempt record")
        for assignment_id in campaign.assignments:
            campaign.records(assignment_id)
    return campaign


def normalize_metrics(metrics):
    """Keep missing values explicit. Report numbers and flags without raw task data."""
    require(isinstance(metrics, dict), "malformed metrics")
    usage = metrics.get("usage", {})
    require(isinstance(usage, dict), "malformed usage")
    for value in usage.values():
        require(value is None or p1_proof.count(value), "invalid usage counter")
    for key, value in metrics.items():
        if key == "usage":
            continue
        require(value is None or type(value) is bool or
                (type(value) in (int, float) and math.isfinite(value) and value >= 0),
                "metrics must be scalar observations")
    calls = metrics.get("calls")
    require(calls is None or p1_proof.count(calls), "invalid model call count")
    cache_read = usage.get("cache_read_input_tokens")
    alias = usage.get("cache_read_tokens")
    require(cache_read is None or alias is None or cache_read == alias, "conflicting cache-read counters")
    result = {key: usage.get(key) for key in USAGE_FIELDS}
    if cache_read is None:
        result["cache_read_input_tokens"] = alias
    return dict(metrics, calls=calls, usage=result)


def paired_rows(rows, assignments):
    groups = defaultdict(list)
    for assignment_id, assignment in assignments.items():
        groups[pair_key(assignment)].append((assignment["arm"], assignment_id))
    pairs = []
    for group in groups.values():
        for (arm, lhs_id), (reference, rhs_id) in combinations(sorted(group, reverse=True), 2):
            lhs, rhs = rows[lhs_id], rows[rhs_id]
            eligible = lhs.get("task_pair_eligible", False) and rhs.get("task_pair_eligible", False)
            record = dict(arm=arm, reference=reference, assignment=lhs_id,
                          reference_assignment=rhs_id, tree_alias=assignments[lhs_id]["tree_alias"],
                          protocol_version=assignments[lhs_id]["protocol_version"],
                          lane=assignments[lhs_id]["lane"], paired=eligible,
                          outcomes=[lhs.get("outcome"), rhs.get("outcome")],
                          validation_status=[lhs["status"], rhs["status"]])
            if eligible:
                record["accepted_delta"] = int(lhs["task_accepted"]) - int(rhs["task_accepted"])
                left, right = lhs["metrics"], rhs["metrics"]
                record["metric_deltas"] = {key: left[key] - right[key] for key in left.keys() & right.keys()
                                           if type(left[key]) in (int, float) and
                                           type(right[key]) in (int, float)}
                record["usage_deltas"] = {
                    key: left["usage"][key] - right["usage"][key]
                    if left["usage"][key] is not None and right["usage"][key] is not None else None
                    for key in USAGE_FIELDS
                }
            pairs.append(record)
    return pairs


class Campaign:
    """An immutable plan with one exclusive start and one terminal record per assignment."""

    def __init__(self, root, run_id, plan, writable):
        self.run_id = run_id
        self.root = root
        self._assignments = {checksum(row): row for row in plan["assignments"]}
        self._writable = writable

    @property
    def assignments(self):
        """Return a copy of the ordered assignment map for execution by the caller."""
        return json.loads(json.dumps(self._assignments))

    def path(self, assignment_id, stage):
        return self.root / ATTEMPTS / f"{assignment_id}.{stage}.json"

    def unexpected_files(self):
        expected = {self.path(key, stage).name for key in self._assignments for stage in STAGES}
        return sum(path.name not in expected and not path.name.startswith(".pending-")
                   for path in (self.root / ATTEMPTS).iterdir())

    def read_record(self, assignment_id, stage):
        path = self.path(assignment_id, stage)
        if not path.exists() and not path.is_symlink():
            return None
        record = read_object(path)
        require(set(record) == {"checksum", "body"} and checksum(record["body"]) == record["checksum"],
                "attempt checksum changed")
        body = record["body"]
        require(isinstance(body, dict) and body.get("run_id") == self.run_id and
                body.get("assignment_id") == assignment_id and body.get("stage") == stage and
                p1_proof.count(body.get("at_ns"), 1), "attempt identity changed")
        return record

    def records(self, assignment_id):
        start = self.read_record(assignment_id, "start")
        end = self.read_record(assignment_id, "terminal")
        if end is not None:
            if start is None:
                start = self.read_record(assignment_id, "start")
            body = end["body"]
            require(start is not None and body.get("start_checksum") == start["checksum"],
                    "terminal receipt does not match its start")
            require(body.get("status") in TERMINAL, "unknown terminal status")
        return start, end

    def write_record(self, assignment_id, stage, **fields):
        body = dict(fields, stage=stage, run_id=self.run_id, assignment_id=assignment_id,
                    at_ns=time.time_ns())
        return publish(self.path(assignment_id, stage), dict(checksum=checksum(body), body=body))

    def start(self, assignment_id):
        """Durably claim an attempt before invocation. A previous claim always returns False."""
        require(self._writable and assignment_id in self._assignments, "cannot start unassigned attempt")
        start, _ = self.records(assignment_id)
        return start is None and self.write_record(assignment_id, "start")

    def finish(self, assignment_id, *, status, observed, metrics=None, proof=None):
        """Record a terminal outcome. Observed identity comes from the executing runtime."""
        require(self._writable and assignment_id in self._assignments, "cannot finish unassigned attempt")
        require(status in TERMINAL and isinstance(observed, dict), "invalid terminal outcome")
        require(set(observed) <= set(IDENTITY), "unexpected observed identity field")
        start, _ = self.records(assignment_id)
        require(start is not None, "terminal receipt requires a start")
        fields = dict(status=status, observed=observed,
                      metrics=normalize_metrics({} if metrics is None else metrics),
                      proof=proof, start_checksum=start["checksum"])
        if not self.write_record(assignment_id, "terminal", **fields):
            _, end = self.records(assignment_id)
            require(all(end["body"].get(key) == value for key, value in fields.items()),
                    "terminal receipt already exists with a different outcome")

    def observation(self, assignment_id, assignment):
        try:
            start, end = self.records(assignment_id)
        except (ValueError, OSError, TypeError, KeyError, OverflowError):
            return dict(status="invalid", phase="unknown", reasons=["invalid_attempt_record"])
        if start is None:
            return dict(status="unstarted", phase="planned", reasons=["unstarted"])
        if end is None:
            return dict(status="started", phase="started", reasons=["started_without_terminal"])

        body = end["body"]
        outcome = body["status"]
        row = dict(status=outcome, phase="terminal", outcome=outcome, task_accepted=outcome == "accepted",
                   reasons=[])
        try:
            metrics = normalize_metrics(body["metrics"])
            observed = body["observed"]
            require(isinstance(observed, dict) and set(observed) <= set(IDENTITY) and
                    all(value is None or type(value) in (str, int) for value in observed.values()),
                    "malformed observed identity")
            require(outcome != "unsupported" or metrics["calls"] in (None, 0),
                    "unsupported attempt has model calls")
        except (ValueError, TypeError, KeyError, OverflowError):
            row.update(status="invalid", reasons=["invalid_terminal_metrics_or_identity"])
            return row
        row["metrics"] = metrics
        row["observed"] = observed
        row["missing_usage"] = [key for key in USAGE_FIELDS if metrics["usage"][key] is None]
        reasons = row["reasons"]
        evidence_mode = assignment["evidence_mode"]
        if (outcome == "unsupported") != (evidence_mode == "unsupported"):
            reasons.append("unexpected_unsupported_status")
        for key in IDENTITY:
            if outcome == "unsupported" and key == "actual_model" and observed.get(key) is None:
                continue
            if observed.get(key) != assignment[key] or type(observed.get(key)) is not type(assignment[key]):
                reasons.append(f"observed_{key}_mismatch")
        row["task_pair_eligible"] = not reasons and outcome in COMPARABLE_OUTCOMES
        if evidence_mode in {"p1_required", "p1_observe"}:
            row["p1"] = p1_proof.validate(body.get("proof"), assignment["fixture"],
                                          row["task_accepted"], expected_attempt_id=assignment_id)
            if evidence_mode == "p1_required" and row["task_accepted"] and not row["p1"]["flags"]["p1_proven"]:
                reasons.append("unproved_p1_claim")
        if outcome == "invalid":
            reasons.append("runner_marked_invalid")
        if reasons:
            row["status"] = "invalid"
        elif outcome == "unsupported":
            reasons.append("planned_unsupported")
        return row

    def report(self, *, final=False):
        """Report all assignments and pair exclusions. Only a complete final report can pass."""
        rows = {key: self.observation(key, assignment) for key, assignment in self._assignments.items()}
        for key, row in rows.items():
            row["assignment"] = {field: value for field, value in self._assignments[key].items()
                                 if field != "fixture"}
        coverage = Counter({status: 0 for status in TERMINAL | {"unstarted", "started"}})
        coverage.update(row["status"] for row in rows.values())
        coverage.update(planned=len(rows),
                        started_records=sum(row["phase"] in ("started", "terminal") for row in rows.values()),
                        terminal=sum(row["phase"] == "terminal" for row in rows.values()),
                        task_accepted=sum(row.get("task_accepted", False) for row in rows.values()),
                        missing_usage=sum(bool(row.get("missing_usage")) and row["outcome"] != "unsupported"
                                          for row in rows.values()))
        outcomes = Counter({status: 0 for status in TERMINAL})
        outcomes.update(row["outcome"] for row in rows.values() if "outcome" in row)
        pairs = paired_rows(rows, self._assignments)
        coverage.update(paired=sum(p["paired"] for p in pairs), planned_pairs=len(pairs))
        p1_lanes = defaultdict(Counter)
        required = set()
        for key, assignment in self._assignments.items():
            mode = assignment["evidence_mode"]
            if mode not in {"p1_required", "p1_observe"}:
                continue
            lane = f'{assignment["lane"]}/{assignment["protocol_version"]}'
            row = rows[key]
            p1_lanes[lane]["assigned"] += 1
            if mode == "p1_required":
                required.add(lane)
            if row["status"] != "invalid" and "p1" in row:
                for field, observed in row["p1"]["flags"].items():
                    p1_lanes[lane][field] += int(observed)
        missing_proof = sorted(lane for lane in required if not p1_lanes[lane]["p1_proven"])
        extra_files = self.unexpected_files()
        complete = (coverage["terminal"] == coverage["planned"] and not coverage["invalid"] and
                    not extra_files and not missing_proof)
        return dict(schema=PLAN_SCHEMA_VERSION, run_id=self.run_id, mode="final" if final else "partial",
                    status=("pass" if complete else "blocked") if final else "partial",
                    complete=complete, coverage=dict(coverage), terminal_outcomes=dict(outcomes),
                    assignments=rows, pairs=pairs,
                    exclusions={key: row["reasons"] for key, row in rows.items() if row["reasons"]},
                    unexpected_attempt_records=extra_files, missing_required_p1_lanes=missing_proof,
                    p1={lane: dict(counts, status="proven" if counts["p1_proven"] else "inconclusive")
                        for lane, counts in p1_lanes.items()})


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--assignments", type=Path, required=True, help="private JSON with an assignments list")
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    try:
        print(issue(args.out, read_object(args.assignments)["assignments"]).run_id)
    except (OSError, ValueError, KeyError, TypeError, OverflowError):
        parser.exit(1, "campaign: invalid assignments or campaign state\n")


if __name__ == "__main__":
    main()
