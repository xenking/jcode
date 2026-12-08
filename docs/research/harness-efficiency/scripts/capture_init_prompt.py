#!/usr/bin/env python3
"""Capture first requests through isolated CLI and task-worker provider routes."""

import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import subprocess
import tempfile
from threading import Thread

MAIN = "MAIN_PROBE return ok after spawning the task worker"
WORKER = "WORKER_PROBE return ok"
ROUTES = {
    "openai-api": "gpt-6.1-sol",
    "anthropic-api": "claude-opus-5-5",
    "opencode-go": "deepseek-v4.1-flash",
}


def compact(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def answer(route, model, action):
    spawn = action == "spawn"
    call = action is not None
    args = (dict(action="spawn", label="capture", isolation="shared", profile="task",
                 prompt=WORKER, intent="Capture one task worker request") if spawn else
            dict(action="await_members", intent="Wait for the capture worker"))
    call_id = f"probe_{action}"
    if route == "openai-api":
        chunk = {"type": "function_call", "id": f"fc_{call_id}", "call_id": f"call_{call_id}",
                 "name": "swarm", "arguments": compact(args)}
        events = ([{"type": "response.output_item.added", "item": {**chunk, "arguments": ""}},
                   {"type": "response.output_item.done", "item": chunk}] if call else
                  [{"type": "response.output_text.delta", "delta": "ok"}])
        events.append({"type": "response.completed", "response": {"id": "resp_probe",
                       "status": "completed", "output": [chunk] if call else [],
                       "usage": {"input_tokens": 1, "output_tokens": 1}}})
    elif route == "anthropic-api":
        block = {"type": "tool_use", "id": f"toolu_{call_id}", "name": "swarm", "input": {}} if call else {"type": "text", "text": ""}
        delta = {"type": "input_json_delta", "partial_json": compact(args)} if call else {"type": "text_delta", "text": "ok"}
        events = [
            {"type": "message_start", "message": {"id": "msg_probe", "type": "message", "role": "assistant", "content": [], "model": model, "usage": {"input_tokens": 1, "output_tokens": 0}}},
            {"type": "content_block_start", "index": 0, "content_block": block},
            {"type": "content_block_delta", "index": 0, "delta": delta},
            {"type": "content_block_stop", "index": 0},
            {"type": "message_delta", "delta": {"stop_reason": "tool_use" if call else "end_turn"}, "usage": {"output_tokens": 1}},
            {"type": "message_stop"},
        ]
    else:
        delta = {"tool_calls": [{"index": 0, "id": f"call_{call_id}", "type": "function",
                                "function": {"name": "swarm", "arguments": compact(args)}}]} if call else {"content": "ok"}
        events = [{"id": "chatcmpl-probe", "model": model, "choices": [{"index": 0, "delta": value, "finish_reason": stop}]}
                  for value, stop in [(delta, None), ({}, "tool_calls" if call else "stop")]]
    frames = [f"event: {event['type']}\n" if route == "anthropic-api" else "" for event in events]
    return ("".join(f"{header}data: {compact(event)}\n\n" for header, event in zip(frames, events)) +
            ("data: [DONE]\n\n" if route == "opencode-go" else "")).encode()


def capture(binary, checkout, owner, route, output, extra_config):
    model = ROUTES[route]
    seen = set()
    continuation = False

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def send(self, content, mime):
            self.send_response(200)
            self.send_header("Content-Type", mime)
            self.send_header("Content-Length", str(len(content)))
            self.end_headers()
            self.wfile.write(content)

        def do_GET(self):
            self.send(compact({"data": [{"id": model, "object": "model", "type": "model", "display_name": model}]}).encode(), "application/json")

        def do_POST(self):
            nonlocal continuation
            raw = self.rfile.read(int(self.headers["Content-Length"]))
            request = json.loads(raw)
            if not any(key in request for key in ("messages", "input")) or "tools" not in request:
                self.send(b"{}", "application/json")
                return
            group = "main" if MAIN.encode() in raw else "task" if WORKER.encode() in raw else None
            action = "spawn" if group == "main" and group not in seen else None
            if group and group not in seen:
                seen.add(group)
                (output / f"{route}.{group}.json").write_bytes(raw)
            elif group == "main":
                path = output / f"{route}.continuation.json"
                if not continuation:
                    continuation = True
                    path.write_bytes(raw)
                    if "task" not in seen:
                        action = "await_members"
            self.send(answer(route, request["model"], action), "text/event-stream")

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = Thread(target=server.serve_forever, daemon=True)
    thread.start()
    endpoint = f"http://127.0.0.1:{server.server_port}/v1"
    try:
        with tempfile.TemporaryDirectory(prefix="jpa-", dir="/tmp") as root:
            root = Path(root)
            home = root / "home"
            jcode = home / ".jcode"
            (jcode / "external").mkdir(parents=True)
            (root / "tmp").mkdir()
            (jcode / "external/AGENTS.md").symlink_to(owner / "AGENTS.md")
            (jcode / "skills").symlink_to(owner / ".jcode/skills", target_is_directory=True)
            (jcode / "config.toml").write_text(f'''[features]
code_mode = true
[tools]
codemode = true
[api_key_profiles.opencode-go]
base_url = "{endpoint}"
{extra_config}
''')
            env = {"HOME": str(home), "JCODE_HOME": str(jcode), "TMPDIR": str(root / "tmp"),
                   "XDG_CONFIG_HOME": str(home / ".config"), "JCODE_TEST_SESSION": "1", "PATH": "/usr/bin:/bin",
                   "OPENAI_API_KEY": "sk-test", "JCODE_OPENAI_API_BASE": endpoint,
                   "JCODE_OPENAI_TRANSPORT": "https", "JCODE_OPENAI_MODEL": ROUTES["openai-api"],
                   "ANTHROPIC_API_KEY": "sk-ant-test", "JCODE_ANTHROPIC_API_BASE": endpoint,
                   "ANTHROPIC_BASE_URL": endpoint,
                   "OPENCODE_GO_API_KEY": "test-key", "NO_PROXY": "127.0.0.1",
                   "HTTPS_PROXY": "http://127.0.0.1:1", "HTTP_PROXY": "http://127.0.0.1:1"}
            with (output / f"{route}.daemon.log").open("w") as daemon_log:
                daemon = subprocess.Popen([binary, "--socket", root / "test.sock", "--no-update", "serve", "-p", route],
                                          cwd=checkout, env=env, stdout=daemon_log, stderr=daemon_log)
            try:
                # A private socket and explicit process lifetime never touch the shared daemon.
                from time import monotonic, sleep
                deadline = monotonic() + 15
                while not (root / "test.sock").exists() and daemon.poll() is None and monotonic() < deadline:
                    sleep(0.05)
                assert (root / "test.sock").exists(), "private daemon never opened its socket"
                model_flag = ["-m", model] if route != "openai-api" else []
                result = subprocess.run([binary, "run", "--no-update", "--no-serverless", "--socket", root / "test.sock",
                                         "-p", route, *model_flag, "-C", checkout, "--json", MAIN],
                                        cwd=checkout, env=env, text=True, capture_output=True, timeout=18)
                (output / f"{route}.cli.log").write_text(result.stdout + result.stderr)
                assert seen == {"main", "task"}, (route, seen, result.returncode, result.stdout[-1500:], result.stderr[-1500:])
            finally:
                if seen != {"main", "task"}:
                    with (output / f"{route}.internal.log").open("w") as debug:
                        for log in jcode.rglob("*.log"):
                            debug.write(log.read_text(errors="replace"))
                if daemon.poll() is None:
                    daemon.terminate()
                    try:
                        daemon.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        daemon.kill()
                        daemon.wait()
    finally:
        server.shutdown()
        server.server_close()
        thread.join()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--owner-home", type=Path, default=Path.home())
    parser.add_argument("--checkout", type=Path, default=Path.cwd())
    parser.add_argument("--route", choices=ROUTES, action="append")
    parser.add_argument("--config", type=Path, help="additional isolated TOML, not the owner's config")
    options = parser.parse_args()
    os.umask(0o077)
    options.output.mkdir(parents=True, exist_ok=True, mode=0o700)
    for route in options.route or ROUTES:
        capture(options.binary.resolve(), options.checkout.resolve(), options.owner_home.resolve(), route,
                options.output, options.config.read_text() if options.config else "")


if __name__ == "__main__":
    main()
