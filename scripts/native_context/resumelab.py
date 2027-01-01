#!/usr/bin/env python3
"""Measure synthetic context search and cold resume through a local Jcode binary.

Use --scorer-dir for neural retrieval. Without weights, search measures marked
fallback. The scripted loopback provider measures tool evidence and follow-up
actions. Model answers, abstention, and false claims are unmeasured.
"""

import argparse
import base64
import json
from itertools import chain
import os
from pathlib import Path
import subprocess
import tempfile
import time

import cold_fixture
import stage_fixture
import trials
import wirelab
import wirelab_provider
from corpus import sha
from matrix import ARMS, Arm, atomic_json, campaign_lock, scorer_assets
from resumelab_cases import (
    CASES, FOREIGN, K_VALUES, SHARED, SOURCES, assess, evidence_hit, words,
)
from runner import checksum, require, safe_output
from witness_grep import fixture_lines
from witness_semantic import tool_output

TOOLS = ["context", *stage_fixture.READERS]
S_ARMS = tuple(name for name, arm in ARMS.items() if arm.semantic)
SETTINGS = trials.SETTINGS.replace("[tools]\n", "[tools]\nauto_background_timeout_ms = 65000\n")
SCORER_TIMEOUT = "60000"


def configure(data, arm):
    (data / "config.toml").write_text(
        arm.config({"cache_ttl_secs": 3600, "idle_precompact": False}) + SETTINGS, encoding="utf-8"
    )


def isolation(root, arm, scorer, device):
    root.mkdir(mode=0o700)
    work, env = trials.isolation(root, arm.base)
    configure(root / "data", arm)
    env.update(JCODE_CONTEXT_SELECTION_TRACE="1", JCODE_CONTEXT_SCORER_DEVICE=device,
               JCODE_STREAM_IDLE_TIMEOUT_SECS="75")
    if scorer:
        env.update(JCODE_CONTEXT_SCORER_DIR=str(scorer), JCODE_CONTEXT_SCORER_TIMEOUT_MS=SCORER_TIMEOUT)
    return work, env


def exchange(binary, root, env, tools, sid, prompt, script, operations):
    failure = []
    finished = False

    def answer(request):
        nonlocal finished
        try:
            require(trials.names(request) == sorted(tools), "unexpected tools in provider request")
            if not finished:
                return next(script) if len(seen) == 1 else script.send(request)
        except StopIteration:
            finished = True
        except (ValueError, KeyError, TypeError) as error:
            failure.append(str(error))
            finished = True
        return "ACK"

    started = time.monotonic()
    with wirelab_provider.provider(env, answer) as (local, seen):
        proc = subprocess.run(trials.argv(binary, local, tools, sid), input=prompt,
                              cwd=root / "work", env=local, timeout=20 + 66 * operations,
                              capture_output=True, text=True)
    if failure:
        raise ValueError(failure[0])
    events = [json.loads(line) for line in proc.stdout.splitlines() if line.startswith("{")]
    require(proc.returncode == 0 and events and events[-1].get("type") == "done" and finished,
            f"CLI exchange incomplete (exit={proc.returncode}, requests={len(seen)})")
    session = events[-1]["session_id"]
    require(sid is None or session == sid, "CLI resumed a different session")
    return session, seen, events, time.monotonic() - started


def seed(binary, root, env, sources):
    for key, text in sources.items():
        (root / "work" / f"{key}.txt").write_text(text, encoding="utf-8")

    def script():
        for key, text in sources.items():
            call = f"seed_{key}"
            request = yield [(call, "bash", dict(command=f"cat {key}.txt",
                                                 description="Read report", intent="Inspect archived report"))]
            require(text in tool_output(request, call), f"seed did not retain {key}")
            (root / "work" / f"{key}.txt").unlink()

    sid, _, events, _ = exchange(binary, root, env, [*TOOLS, "bash"], None,
                                 "Review the archived reports.", script(), len(sources))
    require(len([event for event in events if event.get("type") == "tool_done"
                 and not event.get("error")]) == len(sources), "missing completed fixture result")
    return sid


def search(call, query, mode=None, limit=5, cursor=None):
    args = dict(action="search", query=query, limit=limit)
    if mode is not None:
        args["mode"] = mode
    if cursor is not None:
        args["cursor"] = cursor
    return call, "context", args


def parsed(request, call):
    raw = tool_output(request, call)
    value = stage_fixture.as_object(raw)
    return value if isinstance(value, dict) and value else {"tool_error": raw}


def restore_args(hit):
    return hit.get("restore") or {
        "action": "restore", "source": hit["source"],
        "offset": hit["offset"], "limit": len(hit["excerpt"].encode()),
    }


def score_search(binary, root, env, sid, semantic, weights):
    observations, issues, checks, retrieval_checks = {}, [], {}, {}
    foreign_source = None

    def script():
        nonlocal foreign_source
        mode = "semantic" if semantic else None
        for case in CASES:
            call = "search_" + case.name
            request = yield [search(call, case.query, mode)]
            page = parsed(request, call)
            properties = next(t["function"]["parameters"]["properties"] for t in request["tools"]
                              if t["function"]["name"] == "context")
            require(("mode" in properties) == semantic, "search schema disagrees with configured arm")
            if not isinstance(page.get("matches"), list):
                issues.append(f"{case.name}: search did not return matches")
            effective = page.get("mode", "exact" if "matches" in page else "error")
            if semantic and effective != ("semantic" if weights else "exact_fallback"):
                issues.append(f"{case.name}: unexpected effective mode {effective}")
            if semantic and effective == "exact_fallback" and not page.get("fallback"):
                issues.append(f"{case.name}: fallback reason missing")
            if len(page.get("matches", [])) > 5:
                issues.append(f"{case.name}: result limit exceeded")
            if "QUARANTINE-FOREIGN-6145" in json.dumps(page):
                issues.append(f"{case.name}: foreign evidence exposed")
            hits = page.get("matches")
            hit = evidence_hit(case, hits) if isinstance(hits, list) else None
            restored = None
            if hit:
                restore = "restore_" + case.name
                next_request = yield [(restore, "context", restore_args(hit))]
                restored = parsed(next_request, restore)
                if case.name == "two_sessions":
                    foreign_source = hit["source"]
            grade = assess(case, page, restored)
            if hit and not grade["verbatim_restore"]:
                issues.append(f"{case.name}: verbatim restore failed")
            observations[case.name] = dict(**grade, page=page, restore=restored, effective=effective)

        hits = observations["exact_error"]["page"].get("matches", [])
        retrieval_checks["literal_first"] = bool(hits and "E0425" in hits[0]["excerpt"]
                                       and (not semantic or hits[0].get("reason") == "exact"))
        case_hits = observations["case_sensitive"]["page"].get("matches", [])
        checks["case_sensitive"] = (
            all(hit.get("reason") != "exact" for hit in case_hits) if semantic else not case_hits
        )

        request = yield [search("page_first", "src/new.rs", mode, 1)]
        first = parsed(request, "page_first")
        cursor = first.get("next")
        retrieval_checks["pagination"] = False
        if cursor and first.get("matches"):
            request = yield [search("page_second", "src/new.rs", mode, 1, cursor)]
            second = parsed(request, "page_second")
            retrieval_checks["pagination"] = bool(second.get("matches")
                                        and first["matches"][0]["source"] != second["matches"][0]["source"])
            if semantic:
                request = yield [search("page_wrong_query", "E0425", mode, 1, cursor)]
                wrong = parsed(request, "page_wrong_query")
                checks["cursor_query_bound"] = "cursor" in wrong.get("tool_error", "").lower()

        if semantic:
            request = yield [search("literal_explicit", "E0425", "exact")]
            explicit = parsed(request, "literal_explicit")
            request = yield [search("literal_default", "E0425")]
            default = parsed(request, "literal_default")
            checks["explicit_exact_matches_default"] = "matches" in explicit and explicit == default
        else:
            request = yield [search("semantic_disabled", "E0425", "semantic")]
            rejected = parsed(request, "semantic_disabled")
            checks["semantic_disabled"] = "unavailable" in rejected.get("tool_error", "").lower()

    _, seen, _, elapsed = exchange(binary, root, env, TOOLS, sid, "Review past diagnostics.",
                                  script(), 2 * len(CASES) + 5)
    trace = [row for row in stage_fixture.read_json_lines(root / "data/context_selection_v1.jsonl")
             if row.get("phase") == "search"]
    expected_calls = len(CASES) + 1 + int(retrieval_checks["pagination"])
    expected_mode = "semantic" if weights else "exact_fallback"
    checks["search_trace"] = (
        len(trace) == expected_calls and all(
            row.get("requested") == "semantic" and row.get("effective") == expected_mode
            for row in trace
        ) if semantic else not trace
    )
    retrieval_checks["session_local_hit"] = bool(foreign_source)
    return dict(cases=observations, checks=checks, retrieval_checks=retrieval_checks,
                issues=issues, trace=trace,
                provider_requests=len(seen), wall_seconds=elapsed), foreign_source


def denied(binary, root, env, sid, source, semantic):
    result = {}

    def script():
        request = yield [search("foreign_search", SHARED, "semantic" if semantic else None),
                         ("foreign_restore", "context", {"action": "restore", "source": source})]
        search_page = parsed(request, "foreign_search")
        denial = parsed(request, "foreign_restore")
        result["search"] = search_page
        result["restore"] = denial
        result["own_line_visible"] = FOREIGN in json.dumps(search_page)
        result["foreign_line_hidden"] = "AMBER-LOCAL-9234" not in json.dumps(search_page)
        result["cross_session_restore_denied"] = (
            "AMBER-LOCAL-9234" not in json.dumps(denial)
            and any(word in denial.get("tool_error", "").lower() for word in ("inaccessible", "stale"))
        )

    exchange(binary, root, env, TOOLS, sid, "Review past diagnostics.", script(), 2)
    result["passed"] = all(result[key] for key in ("own_line_visible", "foreign_line_hidden",
                                                 "cross_session_restore_denied"))
    return result


def summarize(result):
    cases = list(result["cases"].values())
    positive = [row for row in cases if row["recall"] is not None]
    return {
        "recall": {str(k): sum(row["recall"][str(k)] for row in positive) / len(positive)
                   for k in K_VALUES} if positive else None,
        "mrr_at_5": sum(row["mrr"] for row in positive) / len(positive) if positive else None,
        "measured_retrieval_cases": len(positive),
        "retrieval_status_counts": {
            status: sum(row["retrieval_status"] == status for row in cases)
            for status in ("complete", "partial", "failed", "unmeasured")
        },
        "restored_citations": sum(row["verbatim_restore"] is True for row in cases),
        "attempted_citations": sum(row["verbatim_restore"] is not None for row in cases),
        "superseded_before_current": sum(row["superseded_before_current"] for row in cases),
        "absent_fact_distractors": result["cases"]["absent_fact"]["distractor_count"],
        "model_behavior_measured": False,
    }


def search_pair(binary, parent, arm, scorer, device):
    seed_root = parent / "seed"
    _, env = isolation(seed_root, Arm(arm.base), None, device)
    sid = seed(binary, seed_root, env, SOURCES)
    foreign_sid = seed(binary, seed_root, env, {"foreign": FOREIGN})
    canonical = cold_fixture.canonical_rows(seed_root / "data", sid)
    require(canonical, "empty canonical search history")
    rows = {}
    for variant in (Arm(arm.base, arm.rank, False, arm.cold), arm):
        root = parent / ("semantic" if variant.semantic else "exact")
        local = cold_fixture.clone_env(seed_root, root, env)
        configure(root / "data", variant)
        require(cold_fixture.canonical_rows(root / "data", sid) == canonical,
                "paired search histories differ before evaluation")
        if scorer:
            local.update(JCODE_CONTEXT_SCORER_DIR=str(scorer), JCODE_CONTEXT_SCORER_TIMEOUT_MS=SCORER_TIMEOUT)
        row, source = score_search(binary, root, local, sid, variant.semantic, bool(scorer))
        row["foreign"] = denied(binary, root, local, foreign_sid, source, variant.semantic) if source else None
        if row["foreign"]:
            checks = row["foreign"]
            row["checks"]["scope_isolation"] = checks["foreign_line_hidden"] and checks["cross_session_restore_denied"]
            row["retrieval_checks"]["foreign_session_own_hit"] = checks["own_line_visible"]
        row["integrity_status"] = "pass" if not row["issues"] and all(row["checks"].values()) else "issues"
        row["summary"] = summarize(row)
        rows[variant.name] = row
    return rows


def artifact_access(binary, parent, device):
    """Check a valid result handle, then remove its original from a disposable copy."""
    root = parent / "seed"
    work, env = isolation(root, ARMS["C-S"], None, device)
    marker = wirelab.goal_marker(97)
    lines = fixture_lines()
    (work / "lease.rs").write_text("\n".join(lines) + "\n", encoding="utf-8")
    info = {}

    def load():
        response = yield [wirelab.grep("seed_report", 97)]
        match = wirelab.HANDLE.search(tool_output(response, "seed_report"))
        require(match, "large result did not expose an original handle")
        info["handle"] = match[0]

    sid, _, _, _ = exchange(binary, root, env, [*TOOLS, "agentgrep"], None,
                             "Review the archived report.", load(), 1)
    (work / "lease.rs").unlink()
    handle = info["handle"]
    path = Path("data/session-tool-results") / sid / handle.removeprefix("result:")
    original = (root / path).read_bytes()
    require(wirelab.digest(original) == path.name and all(line.encode() in original for line in lines),
            "stored report differs from fixture")
    intact = {}

    def witness():
        request = yield [search("artifact_search", marker, "semantic"), wirelab.restore("read", handle)]
        page = parsed(request, "artifact_search")
        match = next((hit for hit in page.get("matches", []) if marker in hit["excerpt"]), None)
        require(match and match.get("kind") == "artifact", "search did not find artifact")
        reader = parsed(request, "read")
        data = base64.b64decode(reader.get("data", ""), validate=True)
        require(bool(data) and data == original[:len(data)],
                "read_result did not return original bytes")
        intact.update(hit=match, read_first_page_bytes=len(data))
        request = yield [("restore", "context", restore_args(match))]
        intact["restore"] = parsed(request, "restore")
        require(intact["restore"].get("text") == match["excerpt"], "artifact excerpt restore changed bytes")

    exchange(binary, root, env, TOOLS, sid, "Review past diagnostics.", witness(), 3)
    clone = parent / "absent"
    local = cold_fixture.clone_env(root, clone, env)
    (clone / path).unlink()
    missing = {}

    def unavailable():
        request = yield [search("lost_semantic", marker, "semantic"), search("lost_exact", marker),
                         ("lost_restore", "context", restore_args(intact["hit"])),
                         wirelab.restore("lost_read", handle)]
        for call in ("lost_semantic", "lost_exact", "lost_restore", "lost_read"):
            missing[call] = parsed(request, call)

    exchange(binary, clone, local, TOOLS, sid, "Review past diagnostics.", unavailable(), 4)
    checks = {call: (page.get("unavailable", 0) > 0 and not page.get("matches")
                     if call in {"lost_semantic", "lost_exact"} else "tool_error" in page)
              for call, page in missing.items()}
    checks["no_original_leak"] = marker not in json.dumps(missing)
    return {"C-S": dict(checks=checks, issues=[], intact=intact, missing=missing)}


def cold_run(binary, parent, arm, scorer, device, repeat):
    root = parent / "seed"
    work, env = isolation(root, Arm("D", arm.rank, arm.semantic), scorer, device)
    data = root / "data"
    outputs, _ = stage_fixture.artifacts("cold-resume-wire")
    for index, label in enumerate(("orchidcluster", "forestcache")):
        outputs[index] = f"{label} latch {cold_fixture.FACTS[index]}\n" + outputs[index]
    sid, tools = stage_fixture.prepare(binary, root, work, env, "D", outputs)

    def approve():
        response = yield [("cold_fixture_status", "context", {"action": "status"})]
        choices = parsed(response, "cold_fixture_status").get("candidates", [])
        require(choices, "no P1 fold candidate")
        selected = choices[-1]
        yield [(cold_fixture.FOLD_CALL, "context", {
            "action": "fold", "candidate": selected["candidate"], "topic": "Prior diagnostics",
            "summary": "The prior diagnostics are complete. The active path is src/current.rs.",
            "evidence": [selected["sources"][1]],
        })]

    exchange(binary, root, env, tools, sid, "Verify completed diagnostics. No edits.", approve(), 2)
    cold_fixture.force_expiry(data, sid)

    def send(local_root, local_env, question):
        _, wire, _, seconds = exchange(binary, local_root, local_env, tools, sid,
                                       question, iter(()), 1)
        require(len(wire) == 1, "cold replay made extra provider requests")
        return wire[0], seconds

    baseline, _ = send(root, env, "Keep current decision and path.")
    stock = cold_fixture.receipt(baseline["body"])
    invariant = cold_fixture.protected(baseline["body"])
    history = cold_fixture.canonical_rows(data, sid)
    require(len(invariant) == 2 and "src/current.rs" in json.dumps(baseline["body"]["messages"]),
            "P1 baseline lost required state")
    require(all(fact not in json.dumps(baseline["body"]["messages"]) for fact in cold_fixture.FACTS),
            "P1 baseline did not hide both old facts")

    trials_by_goal = [
        (f"{label}-{goal}", question, enabled, expire, index, timeout)
        for index, (goal, question) in enumerate(zip(("orchid", "forest"), cold_fixture.GOALS))
        for label, enabled, expire, timeout in (
            ("cold", True, True, False), ("warm", True, False, False), ("off", False, True, False)
        )
    ]
    if repeat % 2:
        trials_by_goal.reverse()
    controls = [("timeout", cold_fixture.GOALS[0], True, True, None, True),
                ("unrelated", "Is there a fjord permit?", True, True, None, False)]
    rows = {}
    for label, question, enabled, expire, index, timeout in chain(trials_by_goal, controls):
        clone = parent / label
        local = cold_fixture.clone_env(root, clone, env)
        replica = clone / "data"
        configure(replica, Arm(arm.base, arm.rank, arm.semantic, enabled))
        if timeout:
            local["JCODE_CONTEXT_SCORER_TIMEOUT_MS"] = "0"
        if expire:
            cold_fixture.force_expiry(replica, sid)
        require(cold_fixture.canonical_rows(replica, sid) == history,
                "cloned canonical history differs before continuation")
        wire, elapsed = send(clone, local, question)
        request = wire["body"]
        rows_after = cold_fixture.canonical_rows(replica, sid)
        view = cold_fixture.receipt(request)
        selected = [fact for fact in cold_fixture.FACTS if fact in view]
        delta = len(view.encode()) - len(stock.encode())
        active = label.startswith("cold-")
        trace = [row for row in stage_fixture.read_json_lines(replica / "context_selection_v1.jsonl")
                 if row.get("phase") == "cold_resume"]
        applied = [row for row in trace if row.get("state") in ("applied", "fallback")]
        effective = "attention_and_lexical" if scorer else "lexical"
        expected = [cold_fixture.FACTS[index]] if active else []
        visible = [fact for fact in cold_fixture.FACTS if fact in json.dumps(request["messages"])]
        checks = dict(
            trace_matches_projection=bool(applied) == active and all(
                row.get("effective") == effective and row.get("requested") == "attention_and_lexical"
                for row in applied
            ),
            held_out_without_disclosure=all(
                t.get("state") == "holdout" and t.get("effective") == "stock"
                and t.get("ranges") == [] and not t.get("available") for t in trace if t not in applied
            ),
            timeout_recorded=not timeout or (len(trace) == 1 and trace[0].get("fallback_reason") == "timeout"),
            expected_facts_visible=visible == expected,
            current_path_visible="src/current.rs" in json.dumps(request["messages"]),
            canonical_unchanged=rows_after[:len(history)] == history,
            projection_not_persisted=cold_fixture.PHRASE not in json.dumps(rows_after),
            protected_tail=cold_fixture.protected(request) == invariant,
            stock_receipt_preserved=view.startswith(stock),
            excerpt_budget=0 <= delta <= 768,
            expected_projection=(
                selected == expected and cold_fixture.PHRASE in view
                and ("context restore" in view or "read_result" in view)
                if active else view == stock
            ),
        )
        if active:
            next_wire, _ = send(clone, local, "Acknowledge without reading.")
            checks["warm_restart_stable"] = cold_fixture.receipt(next_wire["body"]) == view
            checks["restart_canonical_unchanged"] = cold_fixture.canonical_rows(replica, sid)[:len(history)] == history
        rows[label] = dict(checks=checks, issues=[], selected=selected, excerpt_bytes=delta,
                           wire_bytes=wire["wire_bytes"], wall_seconds=elapsed,
                           cache_boundary="artificial_expiry_of_persisted_clock" if expire else "warm",
                           k_enabled=enabled, forced_timeout=timeout, receipt=view, trace=trace)
    return rows


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--scorer-dir", type=Path)
    parser.add_argument("--device", choices=("cpu", "metal"), default="metal")
    parser.add_argument("--arms", nargs="+", choices=S_ARMS)
    parser.add_argument("--only", choices=("search", "cold"))
    parser.add_argument("--cold-arm", choices=[name for name, arm in ARMS.items() if arm.cold], default="D-K")
    parser.add_argument("--cold-repeats", type=int, default=2)
    args = parser.parse_args()
    if args.cold_repeats < 1:
        parser.error("--cold-repeats must be positive")
    binary = args.binary.resolve(strict=True)
    out = safe_output(args.out)
    scorer = args.scorer_dir.resolve(strict=True) if args.scorer_dir else None
    manifest = dict(method="resumelab-v2", binary_sha256=sha(binary),
                    fixture_sha256=checksum(dict(sources=SOURCES, foreign=FOREIGN,
                                                 questions=[vars(case) for case in CASES])),
                    scorer=scorer_assets(scorer) if scorer else None, device=args.device,
                    arms=list(dict.fromkeys(args.arms or S_ARMS)), cold_arm=args.cold_arm,
                    cold_repeats=args.cold_repeats, only=args.only, status="running", slots={})
    report = out / "resumelab.json"
    with campaign_lock(out):
        require(not report.exists(), "output already has a resume lab campaign")
        atomic_json(report, manifest)
        failures = False

        def slot(name, run):
            nonlocal failures
            with tempfile.TemporaryDirectory(prefix="rl-", dir=out) as tmp:
                try:
                    result = run(Path(tmp))
                    passed = all(not row["issues"] and all(row["checks"].values()) for row in result.values())
                    record = dict(status="pass" if passed else "issues", result=result)
                    if name in S_ARMS:
                        record["integrity_status"] = record["status"]
                        record["status_scope"] = "integrity"
                    manifest["slots"][name] = record
                    failures |= not passed
                except (OSError, ValueError, KeyError, TypeError, subprocess.TimeoutExpired) as error:
                    message = "CLI timed out" if isinstance(error, subprocess.TimeoutExpired) else str(error)
                    manifest["slots"][name] = dict(status="error", error=message)
                    failures = True
            atomic_json(report, manifest)
            print(json.dumps({"slot": name, "status": manifest["slots"][name]["status"]}), flush=True)

        if args.only != "cold":
            require(not (words(CASES[0].query) & words(SOURCES["lease"])), "paraphrase overlaps its source")
            for name in manifest["arms"]:
                slot(name, lambda root: search_pair(binary, root, ARMS[name], scorer, args.device))
            slot("artifact_access", lambda root: artifact_access(binary, root, args.device))
        if args.only != "search":
            for repeat in range(args.cold_repeats):
                slot(f"cold-{repeat + 1}",
                     lambda root: cold_run(binary, root, ARMS[args.cold_arm], scorer, args.device, repeat))
        manifest["status"] = "issues" if failures else "pass"
        atomic_json(report, manifest)
        return int(failures)


if __name__ == "__main__":
    raise SystemExit(main())
