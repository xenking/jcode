"""Run serialized subscription continuations. No raw prompts, completions, or credentials in results."""

import argparse
from collections import Counter
from contextlib import contextmanager
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import tempfile
from threading import Timer
import time

from campaign import checksum, publish, read_object
from cases import TYPES
from corpus import sha
from runner import require, safe_output
from trials import ARMS, EFFORT, LIMIT, MODEL, PROTOCOL, argv, isolation, seed, local_provider


def order(tasks):
    for trial in range(2):
        for i, task in enumerate(tasks):
            offset = (trial * 2 + i) % len(ARMS)
            for arm in ARMS[offset:] + ARMS[:offset]:
                yield f'{i + 1}-{trial + 1}-{arm}', task, arm


STOP_SERIES = {"rate_limit", "authentication", "unapproved_tool", "unexpected_changes", "changed_binary"}
OBSERVED_PROVIDERS = {"openai", "openai-compatible", "openrouter"}
OBSERVED_TRANSPORTS = {"https/sse", "https", "http", "sse", "websocket", "websocket/persistent-fresh",
                       "websocket/persistent-replay", "websocket/persistent-reuse"}


def identity(index, case_digest, build, arm, task, subscription):
    return dict(protocol=PROTOCOL, index=index, cases=case_digest, build=build, arm=arm,
                task=task["kind"], effort=EFFORT, model=MODEL, limit=LIMIT, subscription=subscription)


@contextmanager
def series_lock(out, subscribed):
    if not subscribed:
        yield
        return
    with (out / ".subscription.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        yield


def receipts(out, key, attempt_identity):
    flag, receipt = out / (key + ".started"), out / (key + ".json")
    if not flag.exists() and not flag.is_symlink():
        require(not receipt.exists() and not receipt.is_symlink(), "receipt without a prior claim")
        if publish(flag, attempt_identity):
            return receipt, True, None
    require(read_object(flag) == attempt_identity, "different attempt identity")
    if not receipt.exists() and not receipt.is_symlink():
        return receipt, False, None
    record = read_object(receipt)
    require(record["identity"] == attempt_identity, "changed receipt")
    if "checksum" in record:
        require(record["checksum"] == checksum(dict(identity=record["identity"], metrics=record["metrics"])),
                "legacy receipt checksum changed")
    return receipt, False, record["metrics"]


def record_trial(receipt, attempt_identity, binary, task, arm, subscribed):
    require(sha(binary) == attempt_identity["build"], "binary changed before invocation")
    try:
        metrics = trial(binary, task, arm, subscribed)
    except Exception as exc:
        if not subscribed:
            raise
        metrics = dict(stop="infrastructure_" + type(exc).__name__, accepted=False)
    if sha(binary) != attempt_identity["build"]:
        metrics.update(stop="changed_binary", accepted=False)
    record = dict(identity=attempt_identity, metrics=metrics)
    require(publish(receipt, dict(record, checksum=checksum(record))), "receipt already exists")
    return metrics


def policy(root, binary, engine_login):
    # Enforce the read-only subscription boundary in the process as well as the tool list.
    quote = lambda p: json.dumps(str(p))
    return f"""(version 1)
(allow default)
(deny file-write* (require-not (subpath {quote(root)})) (with no-log))
(allow file-write* (literal "/dev/null"))
(deny file-read-data (require-all (subpath {quote(Path.home().resolve())})
    (require-not (literal {quote(binary)})) (require-not (literal {quote(engine_login)}))) (with no-log))
(deny process-exec (require-not (literal {quote(binary)})) (with no-log))
(deny file-write* (literal {quote(engine_login)}) (with no-log))
"""


@contextmanager
def subscription(root, live):
    auth = root / "data/openai-auth.json"
    require(not auth.exists() and not auth.is_symlink(), "fixture contained credentials")
    if not live:
        yield root / "absent-login"
        return
    owner = Path.home() / ".jcode/openai-auth.json"
    require(owner.is_file() and not owner.is_symlink(), "missing subscription")
    state = json.loads(owner.read_bytes())
    selected = state.get("active_openai_account", "primary")
    require(any(a.get("label") == selected and (a.get("expires_at") or 0) > (time.time() + 3600) * 1000
                for a in state.get("openai_accounts", [])), "no fresh selected subscription")
    del state
    before = owner.stat()
    auth.symlink_to(owner)
    try:
        yield owner.resolve()
    finally:
        auth.unlink(missing_ok=True)
        after = owner.stat()
        require((before.st_mtime_ns, before.st_ino, before.st_mode) ==
                (after.st_mtime_ns, after.st_ino, after.st_mode), "subscription file changed")


def call(binary, root, env, tools, sid, prompt, live):
    rows, state = [], {}
    start = time.perf_counter_ns()
    with subscription(root, live) as login:
        command = ["/usr/bin/sandbox-exec", "-p", policy(root, binary, login),
                   *argv(binary, env, tools, sid, live)]
        with tempfile.TemporaryFile() as stderr, subprocess.Popen(
                command, cwd=root / "work", env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                stderr=stderr, start_new_session=True) as child:
            def stop(reason):
                state.setdefault("stop", reason)
                try:
                    os.killpg(child.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
            timer = Timer(110, lambda: stop("timeout"))
            timer.start()
            try:
                child.stdin.write(prompt.encode())
                child.stdin.close()
                for line in child.stdout:
                    if len(line) > 1_000_000:
                        stop("excess_output")
                        break
                    try:
                        event = json.loads(line)
                    except ValueError:
                        stop("bad_ndjson")
                        break
                    if not isinstance(event, dict):
                        stop("bad_ndjson")
                        break
                    rows.append(event)
                    kind = event.get("type")
                    if kind == "start":
                        if event.get("session_id") != sid or event.get("model") != MODEL:
                            stop("wrong_session_or_model")
                    if kind == "done" and event.get("session_id") != sid:
                        stop("wrong_session_or_model")
                    if kind == "tool_start" and event.get("name") not in tools:
                        stop("unapproved_tool")
                    if kind == "text_delta":
                        state.setdefault("ttft_ns", time.perf_counter_ns() - start)
                    if kind == "message_end" and sum(e.get("type") == kind for e in rows) >= LIMIT:
                        if event.get("stop_reason") in ("tool_use", "tool_calls"):
                            stop("budget")
                state["exit_code"] = child.wait()
            finally:
                timer.cancel()
                timer.join()
                if child.poll() is None:
                    stop("interrupted")
            stderr.seek(0)
            errors = stderr.read().lower()
            if state["exit_code"] and "stop" not in state:
                for reason, pattern in (
                        ("authentication", rb"(unauth|401|login|credential|authenticat|log in)"),
                        ("rate_limit", rb"(usage limit|429|rate.?limit|quota)"),
                        ("model_unavailable", rb"(unknown model|not supported|invalid model)"),
                        ("overflow", rb"(too many tokens|context (window|length))"),
                        ("transport", rb"(network|connect|timeout|socket|error sending)"),
                        ("sandbox", rb"(sandbox|not permitted|permission denied)")):
                    if re.search(pattern, errors):
                        state["stop"] = reason
                        break
                state.setdefault("stop", "cli_error")
            if not live and state["exit_code"]:
                raise RuntimeError(f'dry command failed: {state["stop"]}')
    state["elapsed_ns"] = time.perf_counter_ns() - start
    return rows, state


def response_identity(rows):
    """Read serving identity and transport from stream events, excluding CLI configuration."""
    models, providers, connections = set(), set(), set()
    for row in rows:
        if row.get("type") == "upstream_provider":
            provider = row.get("provider")
            provider = provider.lower() if isinstance(provider, str) else None
            providers.add(provider if provider in OBSERVED_PROVIDERS else "other")
            model = row.get("model")
            if model is not None:
                models.add(model if isinstance(model, str) and re.fullmatch(r"gpt-[a-z0-9][a-z0-9._-]{0,63}", model)
                           else "other")
        elif row.get("type") == "connection_type":
            connection = row.get("connection")
            connections.add(connection if isinstance(connection, str) and connection in OBSERVED_TRANSPORTS
                            else "other")

    def unique(values):
        return next(iter(values)) if len(values) == 1 else None

    return dict(actual_model=unique(models), provider=unique(providers), transport=unique(connections))


def grade(rows, state, expected, requested):
    done = next((r for r in reversed(rows) if r.get("type") == "done"), {})
    text = done.get("text", "")
    try:
        obj = json.loads(text.strip().removeprefix("```json").removesuffix("```").strip())
    except ValueError:
        obj = {}
    facts = {k: isinstance(obj, dict) and obj.get(k) == v for k, v in expected.items()}
    invoked = [r for r in rows if r.get("type") == "tool_start"]
    ends = [r for r in rows if r.get("type") == "tool_done"]
    retrieval_tools = ("context", "read_result", "conversation_search")
    actions = Counter(r.get("name") if r.get("name") in retrieval_tools else "other"
                      for r in invoked)
    retrieved = [r for r in ends if r.get("name") in retrieval_tools and not r.get("error")]
    verified = any(expected["id"] in str(r.get("output", "")) for r in retrieved)
    limits_ok = not actions["other"] and len(invoked) == len(ends) and not any(r.get("error") for r in ends)
    accepted = (done and not state.get("stop") and obj == expected and limits_ok
                and (verified or not requested))
    usage = done.get("run_usage") or {}
    calls = sum(r.get("type") == "message_end" for r in rows)
    # Collect only finite action labels. Never write the request or its arguments.
    operations = Counter()
    input_chunks = []
    for event in rows:
        if event.get("type") == "tool_start":
            input_chunks.clear()
        elif event.get("type") == "tool_input" and isinstance(event.get("delta"), str):
            input_chunks.append(event["delta"])
        elif event.get("type") == "tool_exec" and event.get("name") == "context":
            try:
                params = json.loads("".join(input_chunks))
            except ValueError:
                params = {}
            action = params.get("action") if isinstance(params, dict) else None
            operations[action if action in ("search", "restore", "status", "fold") else "unknown"] += 1
            input_chunks.clear()
    def observed(key, choices):
        value = done.get(key)
        return value if value in choices else "other" if value else None
    return dict(state, accepted=bool(accepted), facts=facts, requested=requested, actions=dict(actions),
                operations=dict(operations), response_identity=response_identity(rows),
                observed_provider=observed("upstream_provider", ("openai", "openai-compatible", "openrouter")),
                connection=observed("connection_type", ("https", "http", "websocket", "sse")),
                service_tier=observed("reported_service_tier", ("default", "priority", "standard", "auto")),
                observed_start_model=any(r.get("type") == "start" and r.get("model") == MODEL for r in rows),
                tool_errors=sum(bool(r.get("error")) for r in ends), retrieved_id=verified,
                calls=calls, completed=bool(done), response_sha=hashlib.sha256(text.encode()).hexdigest(),
                usage={k: usage.get(k) for k in ("prompt_tokens", "input_tokens", "cache_read_tokens",
                      "cache_read_input_tokens", "cache_creation_input_tokens", "output_tokens")})


def trial(binary, case, arm, live):
    with tempfile.TemporaryDirectory(prefix="jc-memory-", dir="/tmp") as temp:
        root = Path(temp).resolve()
        work, env = isolation(root, arm)
        sid, tools, prompt, expected, observed = seed(binary, root, env, arm, case)
        if live:
            rows, state = call(binary, root, env, tools, sid, prompt, True)
        else:
            with local_provider(env) as (fiction, seen):
                seen.append({})
                rows, state = call(binary, root, fiction, tools, sid, prompt, False)
                require(len(seen) == 2 and sorted(tools) == sorted(t["function"]["name"]
                        for t in seen[-1]["tools"]), "process isolation failed")
        if list(work.iterdir()):
            state["stop"] = "unexpected_changes"
        result = grade(rows, state, expected, case["kind"] == "requested_restore")
        return dict(result, preparation=observed, kind=case["kind"], arm=arm)


def main():
    os.umask(0o077)
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--base-binary", type=Path, required=True)
    p.add_argument("--binary", type=Path)
    p.add_argument("--cases", type=Path, required=True)
    p.add_argument("--out", type=Path, required=True)
    p.add_argument("--only", choices=ARMS)
    p.add_argument("--pilot", action="store_true")
    p.add_argument("--baseline", action="store_true")
    p.add_argument("--subscription", action="store_true")
    a = p.parse_args()
    data = a.cases.read_bytes()
    tasks = json.loads(data)["tasks"]
    case_digest = hashlib.sha256(data).hexdigest()
    require(tuple(v["kind"] for v in tasks) == TYPES, "invalid cases")
    out = safe_output(a.out) / ("live" if a.subscription else "preflight")
    safe_output(out)
    with series_lock(out.parent, a.subscription):
        for i, (key, task, arm) in enumerate(order(tasks)):
            if a.baseline and (arm != "A" or i >= len(ARMS) * len(tasks)):
                continue
            if a.only and a.only != arm or a.pilot and i != 0:
                continue
            binary = a.base_binary if arm == "A" else a.binary
            require(binary, "need final binary")
            binary = binary.resolve(strict=True)
            attempt_identity = identity(i, case_digest, sha(binary), arm, task, a.subscription)
            receipt, fresh, previous = receipts(out, key, attempt_identity)
            if not fresh:
                if previous is None:
                    print(json.dumps(dict(key=key, status="interrupted_do_not_repeat")), flush=True)
                continue
            metrics = record_trial(receipt, attempt_identity, binary, task, arm, a.subscription)
            print(json.dumps(dict(key=key, status=metrics.get("stop", "completed"),
                                  accepted=metrics["accepted"], calls=metrics.get("calls"))), flush=True)
            if metrics.get("stop") in STOP_SERIES:
                break


if __name__ == "__main__":
    main()
