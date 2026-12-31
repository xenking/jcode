"""Bounded read-only diagnostic trials in disposable Jcode processes, loopback first."""

from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import tempfile
from threading import Thread, Timer
import time

from runner import MODES, checksum, private_env, require, safe_output, settings
from corpus import dump, sha
from cases import materialize, TYPES

MODEL = "gpt-6.2-sol"
EFFORT = "medium"
ARMS = ("A", "C", "D", "B", "A0")
LIMIT = 5
PROTOCOL = 2
SETTINGS = """
[provider]
openai_transport = "https"
openai_service_tier = "default"
openai_auto_banked_reset = false
same_provider_account_failover = false
exhausted_usage_immediate_failover = false
cross_provider_failover = "manual"
max_retries = 1
request_compression = "off"
[memory]
enabled = false
[tools]
profile = "none"
disable_base_tools = true
codemode = false
"""

# The product hands off a slow tool at 3 s. The ranking witnesses require the
# actual result in the next turn. Give every arm the same isolated foreground
# budget, larger than the explicit scorer deadline, including the controls.
SCORER_FOREGROUND = "auto_background_timeout_ms = 65000\n"


class Fixture(BaseHTTPRequestHandler):
    def log_message(self, *_):
        return

    def reply(self, body, mime="application/json"):
        self.send_response(200)
        self.send_header("Content-type", mime)
        self.send_header("Content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        self.reply(json.dumps({"data": [{"id": MODEL, "object": "model"}]}).encode())

    def do_POST(self):
        if self.path != "/v1/chat/completions" or len(self.server.seen) > 4:
            return self.send_error(404)
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        self.server.seen.append(body)
        first = len(self.server.seen) == 1
        call = {"id": "call_local_log", "type": "function", "function": {
            "name": "bash", "arguments": json.dumps({"command": "cat diagnostics.txt",
                "description": "Inspect saved diagnostics", "intent": "Inspect saved diagnostics"})}}
        delta = {"role": "assistant"}
        if first:
            delta["tool_calls"] = [dict(call, index=0)]
        else:
            delta["content"] = "Inspection finished."
        def event(value, finish=None):
            row = dict(id="fixture", object="chat.completion.chunk", model=MODEL,
                       choices=[dict(index=0, delta=value, finish_reason=finish)])
            if finish:
                row["usage"] = dict(prompt_tokens=1, completion_tokens=1, total_tokens=2)
            return ("data: " + json.dumps(row) + "\n\n").encode()
        self.reply(event(delta) + event({}, "tool_calls" if first else "stop") + b"data: [DONE]\n\n",
                   "text/event-stream")


@contextmanager
def local_provider(env):
    with ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as server:
        server.seen = []
        thread = Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True)
        thread.start()
        try:
            yield {**env, "OPENAI_COMPAT_API_KEY": "isolated-fixture",
                   "JCODE_OPENAI_COMPAT_DEFAULT_MODEL": MODEL,
                   "JCODE_OPENAI_COMPAT_API_BASE": f"http://127.0.0.1:{server.server_port}/v1"}, server.seen
        finally:
            server.shutdown()
            thread.join(2)


def argv(binary, env, tools, sid=None, live=False):
    args = [str(binary), "--no-update", "--no-selfdev", "--provider",
            "openai" if live else "openai-compatible", "--model", MODEL, "--socket", env["JCODE_SOCKET"],
            "--disable-base-tools", "--tool-profile", "none", "--tools", ",".join(tools)]
    if sid:
        args.extend(["--resume", sid])
    return args + ["run", "--ndjson"] + (["--effort", EFFORT] if live else []) + ["-"]


def isolation(root, arm):
    work = root / "work"
    work.mkdir()
    env = private_env(root)
    env.update(XDG_CONFIG_HOME=str(root / "home/.config"), XDG_CACHE_HOME=str(root / "home/.cache"),
               JCODE_TELEMETRY="off", JCODE_RUN_AUTO_POKE_MAX_TURNS="1", JCODE_MAX_RETRIES="1",
               JCODE_STREAM_IDLE_TIMEOUT_SECS="60", JCODE_DISABLE_POWER_INHIBIT="1",
               JCODE_BROWSER_HANDOFF_DISABLED="1", GIT_TERMINAL_PROMPT="0")
    (root / "data/config.toml").write_text(settings({}, MODES[arm]) + SETTINGS)
    return work, env


def names(request):
    return sorted(t["function"]["name"] for t in request.get("tools", []))


def fake(binary, root, env, prompt, sid, tools):
    p = subprocess.run(argv(binary, env, tools, sid), input=prompt, cwd=root / "work", env=env,
                       timeout=90 if "JCODE_CONTEXT_SCORER_TIMEOUT_MS" in env else 50,
                       capture_output=True, text=True)
    rows = [json.loads(line) for line in p.stdout.splitlines() if line.startswith("{")]
    require(p.returncode == 0 and rows and rows[-1]["type"] == "done", f"fixture_failed_{p.returncode}")
    return rows


def seed(binary, root, env, arm, case):
    initial, body, prompt, expected = materialize(case)
    path = root / "work/diagnostics.txt"
    path.write_text(body)
    tools = ["read_result", "conversation_search"] + (["context"] if arm in ("B", "C", "D") else [])
    with local_provider(env) as (isolated, seen):
        events = fake(binary, root, isolated, initial, None, tools + ["bash"])
        require(len(seen) == 2 and names(seen[0]) == sorted(tools + ["bash"]),
                "unexpected_seed_surface_" + str([names(s) for s in seen]))
        completed = [e for e in events if e["type"] == "tool_done"]
        require(len(completed) == 1 and completed[0]["name"] == "bash" and not completed[0]["error"],
                "failed to read log")
        sid = events[-1]["session_id"]
        payload, = [m.get("content", "") for m in seen[1]["messages"] if m["role"] == "tool"]
        require(isinstance(payload, str), "unexpected tool response")
        path.unlink()
        # Resume from a copy so the read-only preflight cannot supply an answer to the candidate.
        import shutil
        with tempfile.TemporaryDirectory(dir=root.parent, prefix="jc-dry-") as scratch:
            trial = Path(scratch).resolve()
            _, check_env = isolation(trial, arm)
            for folder in ("sessions", "session-tool-results"):
                if (root / "data" / folder).is_dir():
                    shutil.copytree(root / "data" / folder, trial / "data" / folder)
            check_env.update({k: v for k, v in isolated.items()
                              if k.startswith("JCODE_OPENAI_COMPAT_") or k == "OPENAI_COMPAT_API_KEY"})
            resumed = fake(binary, trial, check_env, prompt, sid, tools)
            require(resumed[-1]["session_id"] == sid and len(seen) == 3, "resume lost history")
            require(names(seen[-1]) == sorted(tools), "unexpected_resume_surface_" + str(names(seen[-1])))
        raw = payload.encode()
        handle = re.search(r"result:([a-f0-9]{64})", payload)
        verified = False
        if handle:
            file = root / "data/session-tool-results" / sid / handle[1]
            verified = file.is_file() and sha(file) == handle[1] and expected["id"] in file.read_text()
        require(verified or expected["id"] in payload, "missing diagnostic")
        require(any(m.get("role") == "tool" and m.get("content") == payload
                    for m in seen[-1]["messages"]), "payload changed on restart")
        digest = bool(re.search(r"Context digest \(\d+ bytes\): result:[0-9a-f]{64}\. Use read_result\.", payload))
        require(not digest or (arm in ("C", "D") and verified), "invalid model receipt")
        info = dict(digest=digest, raw_bytes=len(body.encode()), tool_bytes=len(raw), tool_sha=hashlib.sha256(raw).hexdigest(),
                    handle_verified=verified, source_visible=expected["id"] in payload,
                    tools=names(seen[-1]), instruction_bytes=sum(len(m["content"].encode())
                        for m in seen[-1]["messages"] if m["role"] == "system"),
                    schema_bytes=len(json.dumps(seen[-1]["tools"], separators=(",", ":")).encode()),
                    request_sha=checksum(seen[-1]), schema_sha=checksum(seen[-1]["tools"]))
    return sid, tools, prompt, expected, info


def dry(binary, case, arm):
    with tempfile.TemporaryDirectory(prefix="jc-mem-", dir="/tmp") as d:
        root = Path(d).resolve()
        _, env = isolation(root, arm)
        return seed(binary, root, env, arm, case)[-1]


if __name__ == "__main__":
    os.umask(0o077)
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--binary", type=Path, required=True)
    p.add_argument("--cases", type=Path, required=True)
    p.add_argument("--arm", choices=ARMS, default="A")
    options = p.parse_args()
    for task in json.loads(options.cases.read_bytes())["tasks"]:
        print(json.dumps(dry(options.binary.resolve(), task, options.arm)))
