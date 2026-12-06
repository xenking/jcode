"""Real terminal journeys for idle worker wake, fanout and exec recovery."""
import json
import shutil
import time


def drive(harness, label, token, *, wait_for, require, dump):
    cold = (harness.root / "control/cold-model").exists()
    nested = (harness.root / "nested-lead/.git").is_file()
    require(cold != nested, "Launch with either --cold-workers or --nested-swarm")
    evidence = {}

    def record(key, value):
        evidence[key] = value
        dump(harness.evidence / f"{label}-delivery.json", evidence)

    def members():
        return {m["session_id"]: m for m in harness.debug("swarm:members") if m["is_headless"]}

    def call(action, key, target=None):
        harness.idle()
        key = f"{token}_{key}"
        start = len(harness.records())
        suffix = f":{target}" if target else ""
        before = time.monotonic()
        harness.send(f"[e2e:ready-worker:{action}:{key}{suffix}]")

        def reply():
            return next((m["content"] for r in harness.records()[start:] for m in r["messages"]
                         if m.get("tool_call_id") == f"call_ready_{key}"), None)

        result = wait_for(reply, f"coordinator result for {key}", timeout=5)
        record(key, {"seconds": time.monotonic() - before, "result": result})
        require(not any(text in result for text in ("[Error]", "moved to background", "queued_cold")), result)
        return key, start, result

    def ready(worker):
        return members().get(worker, {}).get("status") == "ready"

    def has_request(seed, receipt, start):
        for row in harness.records()[start:]:
            users = [json.dumps(m.get("content")) for m in row["messages"] if m["role"] == "user"]
            if row["agent"] and all(any(marker in content for content in users) for marker in (seed, receipt)):
                return True
        return False

    def delivery(action, key, workers, target=None, *, wakes=True):
        key, start, _ = call(action, key, target)
        receipt = "worker_receipt_" + key
        if not wakes:
            time.sleep(0.5)
            require(not any(has_request(seed, receipt, start) for seed in workers.values()),
                    f"{action} unexpectedly woke a ready worker")
            return
        for worker, seed in workers.items():
            wait_for(lambda: has_request(seed, receipt, start), f"{worker} inference for {receipt}", timeout=6)
            harness.persisted(worker, receipt)
            wait_for(lambda: ready(worker), f"{worker} ready after {receipt}")

    def spawn(action, key, count):
        prior = members().keys()
        key, _, _ = call(action, key)

        def spawned():
            new = members().keys() - prior
            return new if len(new) == count and all(ready(worker) for worker in new) else None

        created = wait_for(spawned, "spawned workers reached ready")
        worker = next(worker for worker in created if not nested or
                      members()[worker]["working_dir"].endswith("/nested-a"))
        seed = "worker_seed_" + key + ("_leaf" if nested else "")
        saved = harness.persisted(worker, seed)
        if cold:
            require(saved["model"] == "gpt-5.2-chat" and any(
                (m.get("token_usage") or {}).get("prompt_tokens") == 100_000 for m in saved["messages"]),
                "Cold fixture did not fill more than half of the worker context")
        record(key + "_members", {worker: members()[worker] for worker in created})
        return worker, seed

    if cold:
        first, seed_a = spawn("spawn", "spawn_a", 1)
        second, seed_b = spawn("spawn", "spawn_b", 1)
        workers = {first: seed_a, second: seed_b}

        def evicted():
            current = members()
            return all(current[worker]["status"] == "ready" and not current[worker]["provider"] for worker in workers)

        wait_for(evicted, "both ready agents unloaded from memory", timeout=40)
        delivery("wake", "cold_dm", {first: seed_a}, first)
        wait_for(evicted, "both ready agents unloaded before fanout", timeout=40)
        delivery("broadcast", "cold_broadcast", workers)
        return {"worker_sessions": list(workers)}

    worker, seed = spawn("lead", "spawn", 2)
    workers = {worker: seed}
    delivery("wake", "pre_wake", workers, worker)
    delivery("notify", "pre_notify", workers, worker, wakes=False)
    delivery("interrupt", "pre_interrupt", workers, worker, wakes=False)
    harness.idle()
    coordinator = harness.observe("state")["remote_session_id"]
    previous = harness.debug("server:info")["id"]
    reload_id = harness.debug("reload:verify-exec", private_exec=True)["request_id"]

    def successor():
        try:
            current = harness.debug("server:info")["id"]
            return current if current != previous else None
        except (OSError, RuntimeError, ValueError):
            return None

    current = wait_for(successor, "daemon exec successor")
    trace = harness.root / "data/reload-traces" / f"{reload_id}.jsonl"
    shutil.copy2(trace, harness.evidence / f"{label}-exec.jsonl")
    record("exec", {"servers": [previous, current], "recovered_member": members().get(worker)})
    wait_for(lambda: any(c["session_id"] == coordinator for c in harness.debug("clients:map")["clients"]),
             "coordinator reconnect after exec")
    _, _, roster = call("list", "post_list")
    was_ready = evidence["exec"]["recovered_member"]
    delivery("wake", "post_wake", workers, worker)
    delivery("resume", "post_resume", workers, worker)
    require(was_ready and was_ready["status"] == "ready" and not was_ready["provider"] and worker in roster,
            f"Idle leaf was not restored lazily: {was_ready}")
    return {"worker_session": worker, "servers": [previous, current]}
