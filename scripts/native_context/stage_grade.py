"""Join disposable process observations. Never infer a fold from the answer."""

import json
import re
import uuid

from campaign import USAGE_FIELDS
from runner import checksum
from stage_fixture import GROUPS, as_object, digest


def parsed_actions(events):
    """The CLI's argument deltas lack an ID. Discard ambiguous streams."""
    pending, calls, active = {}, [], None
    for event in events:
        kind, key = event.get("type"), event.get("id")
        if kind == "tool_start":
            if pending or key is None:
                return None
            pending[key] = dict(name=event["name"], data=[], id=key)
            active = key
        elif kind == "tool_input":
            if active not in pending:
                return None
            pending[active]["data"].append(event["delta"])
        elif kind == "tool_done":
            if key not in pending or pending[key]["name"] != event["name"]:
                return None
            record = pending.pop(key)
            try:
                args = json.loads("".join(record.pop("data")))
            except (TypeError, ValueError):
                return None
            if not isinstance(args, dict):
                return None
            record.update(args=args,
                          error=event.get("error"), output=event.get("output", ""))
            calls.append(record)
    return calls if not pending else None


def actions(events):
    return parsed_actions(events) or []


def captures(turn):
    wire = turn["wire"]
    groups = []
    for offset in range(0, len(wire), 3):
        part = wire[offset:offset+3]
        if ([r["event"] for r in part] != ["request", "message_start", "message_stop"] or
                len({x["attempt"] for x in part}) != 1 or not part[1].get("served_model")):
            return []
        groups.append(part[0])
    return groups if len({q["attempt"] for q in groups}) == len(groups) else []


def safe_actions(rows, key):
    """Diagnostics for missed transitions. No model text, session IDs or arguments."""
    result = []
    for c in actions(rows):
        args = c["args"]
        op = args.get("action")
        record = dict(id=uuid.uuid5(uuid.UUID(key), "t" + c["id"]).hex,
                      op=op if op in ("status", "fold", "restore", "search") else "other",
                      error=bool(c["error"]))
        for field in ("candidate", "source", "summary"):
            if isinstance(args.get(field), str):
                record[field] = digest(args[field])
        if isinstance(args.get("evidence"), list):
            record["evidence"] = [digest(x) for x in args["evidence"][:12] if isinstance(x, str)]
        obj = as_object(c["output"])
        if isinstance(obj, dict):
            record["candidates"] = len(obj.get("candidates", []))
            if isinstance(obj.get("text"), str):
                record["text_digest"] = digest(obj["text"])
        result.append(record)
    return result


def stable_prefix(request):
    rows = request["messages"]
    end = next((i for i, row in enumerate(rows) if row["counts"][GROUPS-1]), None)
    if end is None or any(r["signature"] for r in rows[:end+1]):
        return None
    return checksum([r["normalized_hash"] for r in rows[:end+1]])


def join(attempt, session, turns, offers, key, originals, markers, source_unchanged):
    """Assemble only the contiguous, independently witnessed part of a trace."""
    result = dict(session_hash=digest(session), attempt_id=attempt, events=[])
    def note(kind, **values):
        result["events"].append(dict(kind=kind, attempt_id=attempt,
            session_hash=result["session_hash"], seq=len(result["events"]), **values))
    if not turns:
        return result
    first = captures(turns[0])
    if not first or not first[0]["fold_allowed"] or not first[0]["context_tool"]:
        return result
    source_sha = digest(originals[0])
    eligible = [r for r in offers if r["session"] == result["session_hash"] and
                r["groups"] == GROUPS and r["turn"] == 0]
    if not eligible or first[0]["wire_counts"] != [1] * (GROUPS + 1):
        return result
    note("eligibility", surface="stages", closed_groups=GROUPS, protected_groups=2)
    matches = [(candidate["candidate"], source["source"]) for row in eligible
               for candidate in row["candidates"] for source in candidate["sources"]
               if source["digest"] == source_sha]
    if not matches:
        return result
    candidate_id, source_id = matches[0]
    candidate = dict(candidate_id=candidate_id, source_sha256=source_sha)
    note("offer", **candidate)
    calls = actions(turns[0]["rows"])
    folding = [c for c in calls if c["name"] == "context" and
               c["args"].get("action") == "fold" and digest(c["args"].get("candidate", "")) == candidate_id]
    if len(folding) != 1 or not any(isinstance(s, str) and digest(s) == source_id
                                   for s in (folding[0]["args"].get("evidence") or [])):
        return result
    call = folding[0]
    note("evidence", **candidate)
    note("fold_request", **candidate)
    match = re.match(r"Context fold (fold:[a-f0-9]{32}) deferred\.", call["output"])
    if not match or call["error"]:
        return result
    block = match[1]
    tool_hash = uuid.uuid5(uuid.UUID(key), "t" + call["id"]).hex
    folded = dict(block_id=block, receipt_id=tool_hash)
    note("deferred", **candidate, **folded)
    def paired(r):
        return any(x["block_id"] == block and x["tool_id"] == tool_hash and x["summary_bytes"] > 0
                   and not any(x["summary_counts"]) for x in r["folds"])
    last = next((r for r in first if paired(r)), None)
    if (last is None or stable_prefix(first[0]) is None or
            any(stable_prefix(q) != stable_prefix(first[0]) or q["wire_counts"][-1] != 1
                for q in first)):
        return result
    note("warm", **folded, prefix_sha256=stable_prefix(last), expected_prefix_sha256=stable_prefix(first[0]),
         original_present=last["wire_counts"][0] == last["logical_counts"][0] == 1)
    if len(turns) < 2 or not captures(turns[1]) or not source_unchanged:
        return result
    outbound = captures(turns[1])[0]
    if (not paired(outbound) or not turns[1]["health"]["resumed"] or not any(
            o["turn"] == 1 and o["cold"] and o["projected"] and o["session"] == result["session_hash"]
            for o in offers)):
        return result
    for kind in ("wire", "logical"):
        actual, control = outbound[kind+"_counts"], outbound["control_"+kind+"_counts"]
        if (not control or control[0] != 1 or control[-1] != 1 or
                actual[GROUPS-2:GROUPS] != [1, 1] or actual[-1] or actual[0]):
            return result
    note("projection", **folded, capture="outbound", request_id=outbound["attempt"],
         source_sha256=source_sha, canonical_sha256=source_sha, logical_match=True, serialized_match=True,
         original_logical_count=outbound["logical_counts"][0],
         original_serialized_count=outbound["wire_counts"][0],
         fact_visible_before_restore=bool(outbound["wire_counts"][-1]),
         logical_bytes=outbound["logical_bytes"], serialized_bytes=outbound["wire_bytes"],
         control_logical_bytes=outbound["control_logical_bytes"],
         control_serialized_bytes=outbound["control_wire_bytes"])
    if len(turns) < 3 or not turns[2]["health"]["resumed"]:
        return result
    followup = captures(turns[2])
    if (len(followup) < 2 or not paired(followup[0]) or followup[0]["wire_counts"][-1] or
            any(r["wire_counts"][-1] for r in captures(turns[1]))):
        return result
    note("restart", generation=1)
    restored = []
    for action in actions(turns[2]["rows"]):
        if (action["name"] != "context" or action["error"] or action["args"].get("action") != "restore"):
            continue
        value = as_object(action["output"])
        restored_id = value.get("source", "").split("#")[0]
        requested = action["args"].get("source", "")
        if digest(restored_id) != source_id or not (requested == block or digest(requested.split("#")[0]) == source_id):
            continue
        if (value.get("text") == originals[0] and value.get("offset") == 0
                and value.get("redacted") is False and value.get("next") is None):
            restored.append(action["id"])
    for rid in restored:
        hashed = uuid.uuid5(uuid.UUID(key), "t" + rid).hex
        first_visible = next((q for q in followup[1:] if q["wire_counts"][-1]), {})
        if (first_visible.get("wire_counts", [0])[-1] == 1 and any(
                t["id"] == hashed and t["kind"] == "result" and t["counts"][-1] == 1
                for row in first_visible["messages"] for t in row["tools"])):
            break
    else:
        return result
    note("restore", block_id=block, source_sha256=source_sha, restored_sha256=source_sha,
         operation="context_restore", authorized=True)
    note("recovered", fact_sha256=digest(markers[-1]), original_in_prefix=bool(followup[0]["wire_counts"][0]))
    if len(turns) == 4 and turns[3]["health"]["resumed"]:
        final = captures(turns[3])
        if final and paired(final[0]) and not any(
                final[0]["messages"][i]["counts"][0] for i in range(len(final[0]["messages"]))
                if not any(t["id"] == hashed for t in final[0]["messages"][i]["tools"])):
            note("restart", generation=2)
    return result


def summarize(turns, expected):
    all_rows = [row for t in turns for row in t["rows"]]
    parsed = [parsed_actions(t["rows"]) for t in turns]
    calls = [c for group in parsed if group for c in group]
    starts = sum(row["type"] == "tool_start" for row in all_rows)
    ends = [row for row in all_rows if row["type"] == "tool_done"]
    traffic = [event for t in turns for event in t["wire"] if event["event"] == "request"]
    replies = [r for r in all_rows if r["type"] == "done"]
    usage = [r.get("run_usage") or {} for r in replies]
    def count(field):
        values = [u.get(field, u.get("cache_read_tokens") if field == "cache_read_input_tokens" else None)
                  for u in usage]
        if len(values) == len(turns) and values and all(type(v) is int for v in values):
            return sum(values)
    ops = [c["args"].get("action") for c in calls if c["name"] == "context"]
    text = replies[2]["text"] if len(replies) >= 3 else ""
    answer = as_object(text)
    # Debug only. A correct object inside extra prose never passes the rubric.
    embedded = 0
    for match in re.finditer(r"\{", text):
        try:
            obj, _ = json.JSONDecoder().raw_decode(text, match.start())
        except ValueError:
            continue
        embedded += obj == expected
    if not isinstance(answer, dict):
        answer = {}
    return dict(calls=len(traffic) or None, message_ends=sum(e["type"]=="message_end" for e in all_rows),
        usage={k: count(k) for k in USAGE_FIELDS}, tool_calls=starts,
        ambiguous_tools=any(group is None for group in parsed),
        tool_errors=sum(bool(row.get("error")) for row in ends),
        read_result=sum(c["name"]=="read_result" for c in calls),
        conversation_search=sum(c["name"]=="conversation_search" for c in calls),
        status_calls=ops.count("status"), searches=ops.count("search"), restores=ops.count("restore"),
        requested_folds=ops.count("fold"), elapsed_ns=sum(t["health"]["elapsed_ns"] for t in turns),
        ttft_ns=turns[0]["health"].get("ttft_ns") if turns else None,
        received_turns=len(replies), wire_bytes=sum(q["wire_bytes"] for q in traffic),
        correct_tag=answer.get("tag")==expected["tag"], latest_decision=answer.get("decision")==expected["decision"],
        renamed_path=answer.get("path")==expected["path"], answer_exact=answer==expected,
        embedded_match_count=embedded, answer_bytes=len(text.encode()),
        label_mentioned=expected["tag"] in text, answer_fields=len(answer))
