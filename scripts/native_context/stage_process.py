"""A read-only direct OAuth session for the synthetic long-context experiment."""

from contextlib import contextmanager
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import tempfile
from threading import Timer
import time

import live
from runner import require
from stage_fixture import EFFORT, READERS, read_json_lines
from trials import argv


def direct_route():
    # No interception or directory-wide credential mounts.
    status = subprocess.run(["/usr/sbin/scutil", "--proxy"], check=True, timeout=10,
                            capture_output=True, text=True)
    require(not re.search(r"(?:HTTP|HTTPS|SOCKS|ProxyAutoConfig|ProxyAutoDiscovery)Enable\s*:\s*1",
                          status.stdout), "system proxy enabled")


def ready(minimum_seconds):
    owner = Path.home() / ".jcode/auth.json"
    require(owner.is_file() and not owner.is_symlink(), "no direct OAuth login")
    catalog = json.loads(owner.read_bytes())
    active = catalog.get("active_anthropic_account")
    selected = [r for r in catalog.get("anthropic_accounts", []) if r.get("label") == active]
    require(len(selected) == 1 and selected[0].get("subscription_type") and
            selected[0].get("expires", 0) > (time.time() + minimum_seconds) * 1000,
            "no fresh subscription")
    return owner.resolve()


@contextmanager
def grant(home, live_call):
    if not live_call:
        yield home / "no-login"
        return
    direct_route()
    owner = ready(900)
    link = home / "auth.json"
    require(not link.exists() and not link.is_symlink(), "auth already exists")
    state = owner.stat()
    link.symlink_to(owner)
    try:
        yield owner
    finally:
        link.unlink(missing_ok=True)
        current = owner.stat()
        require((state.st_ino, state.st_mtime_ns, state.st_mode) ==
                (current.st_ino, current.st_mtime_ns, current.st_mode), "owner login changed")


def events(home):
    return read_json_lines(home / "native-proof.jsonl")


def command(binary, env, tools, session, model):
    values = argv(binary, env, tools, session, True)
    values[values.index("--provider")+1] = "claude"
    values[values.index("--model")+1] = model
    values[values.index("--effort")+1] = EFFORT
    return values


def invoke(binary, home, env, tools, sid, model, prompt, max_calls, timeout=160, local=None):
    require(sorted(tools) == sorted(READERS + ["context"]), "unsafe tools")
    require(Path(env["JCODE_HOME"]) == home and home.parent == Path("/tmp").resolve()
            and home.name.startswith("jcode-native-proof-") and not home.is_symlink()
            and not list((home / "work").iterdir()), "not a disposable home")
    live_call = local is None
    first = len(events(home))
    rows, health = [], dict(stop=None)
    start = time.perf_counter_ns()
    with grant(home, live_call) as login:
        args = command(binary, env, tools, sid, model) if live_call else argv(binary, local, tools, sid, False)
        args = ["/usr/bin/sandbox-exec", "-p", live.policy(home, binary, login)] + args
        with tempfile.TemporaryFile() as errors, subprocess.Popen(
                args, cwd=home / "work", env=env if live_call else local,
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=errors, start_new_session=True) as child:
            def stop(reason):
                if not health["stop"]:
                    health["stop"] = reason
                try:
                    os.killpg(child.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
            timer = Timer(timeout, lambda: stop("timeout"))
            timer.start()
            try:
                child.stdin.write(prompt.encode())
                child.stdin.close()
                for line in child.stdout:
                    if len(line) > 1_000_000 or len(rows) > 100000:
                        stop("output_limit")
                        break
                    try:
                        item = json.loads(line)
                    except ValueError:
                        stop("bad_ndjson")
                        break
                    rows.append(item)
                    kind = item.get("type")
                    if kind == "start" and (item.get("session_id") != sid or
                                            (live_call and item.get("model") != model)):
                        stop("model_or_session")
                    if kind == "tool_start" and item.get("name") not in tools:
                        stop("unexpected_tool")
                    if kind == "text_delta":
                        health.setdefault("ttft_ns", time.perf_counter_ns() - start)
                    if kind == "message_end" and sum(r["type"] == kind for r in rows) >= max_calls:
                        if item.get("stop_reason") in ("tool_use", "tool_calls"):
                            stop("budget")
                health["exit"] = child.wait()
            finally:
                timer.cancel()
                timer.join()
                if child.poll() is None:
                    stop("interrupted")
            if health["exit"] and not health["stop"]:
                errors.seek(0)
                classification = errors.read().lower()
                for label, pattern in [
                    ("authentication", rb"unauth|401|403|login|credential|authenticat|log in"),
                    ("rate_limit", rb"usage limit|429|rate.?limit|quota|exhaust"),
                    ("model_unavailable", rb"unknown model|not supported|invalid model|not_found_error|404"),
                    ("effort", rb"effort|thinking"),
                    ("context", rb"maximum context|too many tokens|context (window|length)"),
                    ("transport", rb"network|connect|timeout|socket|error sending"),
                    ("sandbox", rb"sandbox|not permitted|permission denied"),
                ]:
                    if re.search(pattern, classification):
                        health["stop"] = label
                        break
                health["stop"] = health["stop"] or "cli_error"
    health["elapsed_ns"] = time.perf_counter_ns() - start
    health["resumed"] = any(r.get("type") == "start" and r.get("session_id") == sid for r in rows)
    if list((home / "work").iterdir()):
        health["stop"] = "unexpected_writes"
    return rows, events(home)[first:], health
