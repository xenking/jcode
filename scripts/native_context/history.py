"""Audit an immutable filtered Jcode ledger without exporting identifiers or transcript text."""

import argparse
from collections import Counter, defaultdict
from contextlib import closing
import json
import os
from pathlib import Path
import re
import sqlite3
import tempfile
import shutil

from corpus import LEDGER, dump, family
from runner import read_manifest, require, safe_output


def route_label(value):
    if re.fullmatch(r"(?:gpt-[0-9.]+(?:-(?:sol|astra|terra|mini|codex))?|claude-(?:sonnet|opus|fable|haiku)-[0-9.-]+)", value or ""):
        return value
    return family(value)


def audit(db, samples):
    schema = {t for t, in db.execute("SELECT name FROM sqlite_master WHERE type IN ('table','view')")}
    if "requests" not in schema:
        return {"status": "unavailable"}
    db.row_factory = sqlite3.Row
    known = {s["id"]: s for s in samples}
    stats = "request_stats" in schema
    query = "SELECT r.*, " + ("s.cache_write, s.cost_micros, s.estimated_cost" if stats else
                              "NULL AS cache_write, NULL AS cost_micros, NULL AS estimated_cost")
    query += " FROM requests r"
    if stats:
        query += " LEFT JOIN request_stats s USING(request_id)"
    total, groups, sessions, unique = Counter(), defaultdict(Counter), set(), set()
    for row in db.execute(query):
        sid = row["session_id"]
        require(sid in known and row["request_id"] not in unique, "ledger attribution failure")
        sessions.add(sid)
        unique.add(row["request_id"])
        sample = known[sid]
        label = "/".join((sample["role"], route_label(row["model"]), "hit" if row["cached_input"] else "cold"))
        for counts in (total, groups[label]):
            counts.update(with_usage=1, input=row["cached_input"] + row["uncached_input"],
                          output=row["output"], cache_read=row["cached_input"],
                          uncached=row["uncached_input"], cache_write=row["cache_write"] or 0,
                          write_observed=int(row["cache_write"] is not None))
            if row["cost_micros"] is not None:
                key = "api_equivalent" if row["estimated_cost"] else "metered"
                counts[key + "_micros"] += row["cost_micros"]
                counts[key + "_requests"] += 1
            else:
                counts["unpriced_usage"] += 1
    if "unknown_attempts" in schema:
        for row in db.execute("SELECT session_id, model FROM unknown_attempts"):
            require(row["session_id"] in known, "attempt out of scope")
            label = "/".join((known[row["session_id"]]["role"], route_label(row["model"]), "unknown"))
            groups[label]["without_usage"] += 1
            total["without_usage"] += 1
    total["attempts"] = total["with_usage"] + total["without_usage"]
    total["sessions_with_usage"] = len(sessions)
    total["unpriced_attempts"] = total["without_usage"] + total["unpriced_usage"]
    if "request_context" in schema:
        count = lambda sql: db.execute(sql).fetchone()[0]
        require(not count("SELECT COUNT(*) FROM request_context c JOIN requests r USING(request_id) WHERE c.session_id!=r.session_id"),
                "request belongs to another session")
        total.update(context_without_usage=count(
            "SELECT COUNT(*) FROM request_context c LEFT JOIN requests r USING(request_id) WHERE r.request_id IS NULL AND NOT c.unsent"),
            usage_without_context=count(
            "SELECT COUNT(*) FROM requests r LEFT JOIN request_context c USING(request_id) WHERE c.request_id IS NULL"),
            unsent=count("SELECT COUNT(*) FROM request_context WHERE unsent"))
    worker = Counter()
    if "worker_outcomes" in schema:
        for row in db.execute("SELECT * FROM worker_outcomes"):
            require(row["session_id"] in known and row["coordinator_session_id"] in known, "worker out of scope")
            require(known[row["session_id"]]["tree"] == known[row["coordinator_session_id"]]["tree"],
                    "worker outside task")
            worker["outcomes"] += 1
            for k in ("provider_requests", "requests_with_usage", "tool_calls", "tool_errors", "priced_requests"):
                worker[k] += row[k]
            worker[row["terminal_state"]] += 1
    prefix = {}
    if "session_first_prefix" in schema:
        prefix = dict(db.execute("""SELECT count(*) AS sessions, sum(system_bytes) AS system_bytes,
             sum(tool_definition_bytes) AS tools_bytes FROM session_first_prefix""").fetchone())
    return dict(status="observed", totals=total, groups=groups, outcomes_subset=worker, prefix_subset=prefix)


def main():
    os.umask(0o077)
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--manifest", type=Path, required=True)
    p.add_argument("--out", type=Path, required=True)
    a = p.parse_args()
    manifest = read_manifest(a.manifest)
    source = a.manifest.parent / "snapshot" / LEDGER
    safe_output(a.out.parent)
    if source.is_file():
        with tempfile.TemporaryDirectory(dir=a.out.parent) as d:
            copy = Path(d).resolve() / LEDGER
            shutil.copyfile(source, copy)
            with closing(sqlite3.connect(copy.as_uri() + "?mode=ro&immutable=1", uri=True)) as db:
                result = audit(db, manifest["sessions"])
    else:
        result = {"status": "unavailable"}
    dump(a.out, result)
    print(json.dumps(result.get("totals", {}), sort_keys=True))


if __name__ == "__main__":
    main()
