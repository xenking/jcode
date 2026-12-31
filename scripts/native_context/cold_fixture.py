"""Drive cold resume against copied synthetic sessions and inspect the provider requests."""

from argparse import ArgumentParser
import json
from pathlib import Path
import shutil

from runner import require
from stage_fixture import GROUPS, artifacts, as_object, environment, prepare, provider
import trials


FOLD_CALL = "cold_fixture_fold"
PHRASE = "Historical excerpts from completed tools."
FACTS = ("CALIBRATION-ORCHID-8201", "CALIBRATION-FOREST-3912")
GOALS = ("Recover the orchidcluster latch.", "Recover the forestcache latch.")


def config(root, enabled):
    path = root / "config.toml"
    text = path.read_text()
    lines = [line for line in text.splitlines() if not line.startswith(
        ('"cache_ttl_secs"', 'cache_ttl_secs', 'native_cold_resume')
    )]
    lines[1:1] = [
        'cache_ttl_secs = 3600',
        f'native_cold_resume = {str(enabled).lower()}',
    ]
    path.write_text("\n".join(lines) + "\n")


def session_files(root, sid):
    return root / "sessions" / f"{sid}.json", root / "sessions" / f"{sid}.journal.jsonl"


def canonical_rows(root, sid):
    snapshot_file, journal_file = session_files(root, sid)
    rows = json.loads(snapshot_file.read_text()).get("messages", [])
    if journal_file.is_file():
        for line in journal_file.read_text().splitlines():
            rows.extend(json.loads(line).get("append_messages", []))
    return rows


def force_expiry(root, sid):
    """Edit the cache clock only. This is an artificial cache loss in a disposable copy."""
    snapshot_file, journal_file = session_files(root, sid)
    aged = "2001-01-01T00:00:00Z"
    snapshot = json.loads(snapshot_file.read_text())
    snapshot["last_provider_request_at"] = aged
    snapshot_file.write_text(json.dumps(snapshot))
    if journal_file.is_file():
        entries = [json.loads(line) for line in journal_file.read_text().splitlines()]
        for entry in entries:
            entry["meta"]["last_provider_request_at"] = aged
        journal_file.write_text("".join(json.dumps(entry) + "\n" for entry in entries))


def clone_env(source, root, env):
    shutil.copytree(source, root)
    return {key: value.replace(str(source), str(root)) for key, value in env.items()}


def send(binary, root, env, sid, tools, prompt, reply=None):
    with provider(env, reply or (lambda *_: "ACK")) as (local, seen):
        events = trials.fake(binary, root, local, prompt, sid, tools)
        require(events[-1]["session_id"] == sid, "fixture switched sessions")
        require(all(trials.names(request) == sorted(tools) for request in seen),
                "fixture tool availability changed")
        require(bool(seen), "fixture sent no provider request")
        return seen


def receipt(request):
    records = [message["content"] for message in request["messages"]
               if message.get("tool_call_id") == FOLD_CALL]
    require(len(records) == 1, "fixture did not replay the canonical fold receipt")
    return records[0]


def protected(request):
    messages = request["messages"]
    return [m for m in messages if m.get("tool_call_id") in {
        f"call_synthetic_group_{GROUPS-1}", f"call_synthetic_group_{GROUPS-2}"
    }]


def verify(binary):
    outputs, markers = artifacts("cold-resume-wire")
    for index, label in enumerate(("orchidcluster", "forestcache")):
        outputs[index] = f"{label} latch {FACTS[index]}\n" + outputs[index]
    with environment("D", markers) as (root, _, _, env):
        config(root, False)
        sid, tools = prepare(binary, root, root / "work", env, "D", outputs)

        def approve(request, index):
            if index == 0:
                return "cold_fixture_status", "context", {"action": "status"}
            if index == 1:
                offers = as_object(request["messages"][-1]["content"])["candidates"]
                selected = offers[-1]
                return FOLD_CALL, "context", {
                    "action": "fold",
                    "candidate": selected["candidate"],
                    "topic": "Prior diagnostics",
                    "summary": "The prior diagnostics are complete. The active path is src/current.rs.",
                    "evidence": [selected["sources"][1]],
                }
            return "APPROVED"

        send(binary, root, env, sid, tools, "Verify completed diagnostics. No edits.", approve)
        force_expiry(root, sid)
        seed_requests = send(binary, root, env, sid, tools, "Keep current decision and path.")
        stock = receipt(seed_requests[0])
        invariant = protected(seed_requests[0])
        require(len(invariant) == 2, "baseline lost protected groups")
        require(all(fact not in json.dumps(seed_requests[0]["messages"]) for fact in FACTS),
                "baseline P1 fold did not hide both old facts")
        baseline_rows = canonical_rows(root, sid)

        def run_clone(label, question, enabled, expire, timeout=False):
            clone = root.with_name(f"{root.name}-{label}")
            local = clone_env(root, clone, env)
            if timeout:
                local["JCODE_CONTEXT_SCORER_TIMEOUT_MS"] = "0"
            try:
                config(clone, enabled)
                if expire:
                    force_expiry(clone, sid)
                require(canonical_rows(clone, sid) == baseline_rows,
                        "cache fixture changed canonical history before the run")
                request, = send(binary, clone, local, sid, tools, question)
                rows = canonical_rows(clone, sid)
                require(rows[:len(baseline_rows)] == baseline_rows,
                        "cold resume edited canonical history")
                require(PHRASE not in json.dumps(rows), "projection marker entered canonical history")
                require(protected(request) == invariant, "cold resume altered protected state")
                view = receipt(request)
                require(view.startswith(stock), "cold resume changed the canonical receipt")
                if label == "cold-a":
                    warm, = send(binary, clone, local, sid, tools, "Acknowledge without reading.")
                    require(receipt(warm) == view, "warm restart changed the prior representation")
                return view, len(json.dumps(request["messages"]).encode())
            finally:
                shutil.rmtree(clone)

        first, wire_a = run_clone("cold-a", GOALS[0], True, True)
        second, wire_b = run_clone("cold-b", GOALS[1], True, True)
        warm, wire_warm = run_clone("warm", GOALS[0], True, False)
        off, wire_off = run_clone("off", GOALS[0], False, True)
        timeout, _ = run_clone("timeout", GOALS[0], True, True, timeout=True)
        unrelated, _ = run_clone("unrelated", "Is there a fjord permit?", True, True)

        require(warm == off == timeout == unrelated == stock,
                "control request changed the stock P1 representation")
        for index, view in enumerate((first, second)):
            require(PHRASE in view and FACTS[index] in view and FACTS[1 - index] not in view,
                    f"cold clone {index} selected the wrong original content")
            require("context restore" in view or "read_result" in view, "missing recovery pointer")
            require(len(view.encode()) - len(stock.encode()) <= 768, "excerpt budget exceeded")
        return {
            "status": "pass",
            "cache_boundary": "artificial_expiry_of_persisted_clock",
            "route": "loopback_openai_compatible",
            "selected": ["orchidcluster", "forestcache"],
            "wire_message_bytes": {"cold_a": wire_a, "cold_b": wire_b,
                                   "warm": wire_warm, "k_off": wire_off},
            "controls": ["warm", "k_off", "timeout", "unrelated", "warm_restart",
                         "canonical_history", "protected_tail"],
        }


if __name__ == "__main__":
    parser = ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=Path)
    print(json.dumps(verify(parser.parse_args().binary.resolve()), indent=2))
