#!/usr/bin/env python3
"""Exercise required egress against a running isolated daemon and loopback proxy.

Usage: python3 required_egress.py /path/to/jcode evidence-dir
"""

import json
import os
from pathlib import Path
import queue
import socket
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

MODEL = "gpt-6.2-sol"
ACK = "same turn after egress recovery"
WAIT = "waiting for egress proxy 'corp': connection refused"


class Responses(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def reply(self, body, media):
        self.send_response(200)
        self.send_header("content-type", media)
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        models = {"data": [{"id": MODEL, "object": "model"}]}
        self.reply(json.dumps(models).encode(), "application/json")

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["content-length"])))
        self.server.requests.append((self.server.role, request["model"], self.path))
        if self.server.cut_next_response:
            self.server.cut_next_response = False
            stop_endpoint(self.server)
            event = {"type": "response.output_text.delta", "delta": "discard this interrupted output"}
            self.reply(f"data: {json.dumps(event)}\n\n".encode(), "text/event-stream")
            return
        response = {
            "id": "resp_egress", "model": MODEL, "status": "completed",
            "usage": {"input_tokens": 12, "output_tokens": 3, "total_tokens": 15},
        }
        events = [{"type": "response.output_text.delta", "delta": ACK},
                  {"type": "response.completed", "response": response}]
        self.reply("".join(f"data: {json.dumps(event)}\n\n" for event in events).encode(), "text/event-stream")


def start_endpoint(port, role, requests):
    server = ThreadingHTTPServer(("127.0.0.1", port), Responses)
    server.role, server.requests = role, requests
    server.cut_next_response = False
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server


def stop_endpoint(server):
    server.shutdown()
    server.server_close()


class Client:
    def __init__(self, path, transcript):
        self.socket = socket.socket(socket.AF_UNIX)
        self.socket.connect(str(path))
        self.incoming = queue.Queue()
        self.observed = []
        self.thread = threading.Thread(target=self.read, args=(transcript,), daemon=True)
        self.thread.start()

    def read(self, transcript):
        with self.socket.makefile("rb") as stream, transcript.open("wb") as evidence:
            for raw in stream:
                evidence.write(raw)
                evidence.flush()
                self.incoming.put(json.loads(raw))
        self.incoming.put(None)

    def send(self, kind, id_, **fields):
        request = dict(type=kind, id=id_, **fields)
        self.socket.sendall((json.dumps(request) + "\n").encode())

    def next(self, timeout=15):
        event = self.incoming.get(timeout=timeout)
        assert event is not None, "daemon closed the socket"
        assert event["type"] != "error", event
        assert not event.get("phase", "").startswith("retrying"), event
        if event["type"] == "model_changed":
            assert event["model"] == MODEL, event
        self.observed.append(event)
        return event

    def until(self, condition, timeout=20):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            event = self.next(max(0, deadline - time.monotonic()))
            if condition(event):
                return event
        raise AssertionError("expected daemon event was not emitted")

    def done(self, request_id, start=0, timeout=20):
        finished = lambda event: event["type"] == "done" and event.get("id") == request_id
        if not any(map(finished, self.observed[start:])):
            self.until(finished, timeout)
        text = []
        for event in self.observed[start:]:
            if event["type"] == "retry_rollback":
                text.clear()
            elif event["type"] == "text_delta":
                text.append(event["text"])
        assert "".join(text) == ACK, text

    def close(self):
        self.socket.shutdown(socket.SHUT_RDWR)
        self.socket.close()
        self.thread.join(timeout=3)


def prove(binary, evidence, mode, action):
    requests = []
    origin = start_endpoint(0, "direct", requests)
    proxy = start_endpoint(0, "proxy", requests)
    port = proxy.server_port
    with tempfile.TemporaryDirectory(prefix="jcode-egress-", dir="/tmp") as name:
        root = Path(name)
        for part in ("data", "home", "tmp", "work"):
            (root / part).mkdir()
        path = root / "daemon.sock"
        (root / "data/config.toml").write_text(f"""[provider]
openai_transport = 'https'
request_compression = 'off'
[routing]
mode = '{mode}'
[[routing.accounts]]
id = 'openai'
priority = 1
egress = 'corp'
[egress.corp]
url = 'http://127.0.0.1:{port}'
required = {str(action != 'optional').lower()}
""")
        env = dict(PATH=os.defpath, HOME=str(root / "home"), JCODE_HOME=str(root / "data"),
                   JCODE_RUNTIME_DIR=str(root), TMPDIR=str(root / "tmp"), JCODE_TEST_SESSION="1",
                   JCODE_NO_MENUBAR="1", JCODE_TELEMETRY="off", OPENAI_API_KEY="sk-isolated-verify",
                   JCODE_OPENAI_API_BASE=f"http://127.0.0.1:{origin.server_port}/v1")
        label = f"{mode}-{action}"
        args = [str(binary), "--no-update", "--no-selfdev", "--provider", "openai-api", "--model", MODEL,
                "--socket", str(path), "--tool-profile", "none", "serve"]
        client = None
        with (evidence / f"{label}.daemon.log").open("wb") as daemon_log:
            daemon = subprocess.Popen(args, cwd=root / "work", env=env, stdout=daemon_log, stderr=daemon_log)
            try:
                deadline = time.monotonic() + 15
                while not path.exists():
                    assert daemon.poll() is None and time.monotonic() < deadline
                    time.sleep(.05)
                client = Client(path, evidence / f"{label}.events.jsonl")
                client.send("subscribe", 1, working_dir=str(root / "work"), supports_server_failover=True)
                client.until(lambda event: event["type"] == "session")
                client.until(lambda event: event["type"] == "done" and event.get("id") == 1)
                client.send("message", 2, content="warm the preserved session")
                client.done(2)
                assert len(requests) == 1 and requests[0][:2] == ("proxy", MODEL), requests
                if action == "midstream":
                    proxy.cut_next_response = True
                else:
                    stop_endpoint(proxy)
                    proxy = None
                    if mode == "auto":
                        # Let the routing snapshot's successful probe expire so
                        # this case exercises admission before provider startup.
                        time.sleep(5.2)
                    with socket.socket() as check:
                        assert check.connect_ex(("127.0.0.1", port)) != 0
                start = len(client.observed)
                client.send("message", 3, content="continue this turn after egress returns")
                requests_while_down = 2 if action == "midstream" else 1
                if action != "optional":
                    client.until(lambda event: event["type"] == "connection_phase" and event["phase"] == WAIT)
                    if action == "midstream":
                        proxy = None  # The response handler stopped the listener.
                        assert any(e["type"] == "retry_rollback" for e in client.observed[start:])
                    if action in ("auto", "manual"):
                        # Stay down past the legacy 1s + 2s + 4s budget.
                        time.sleep(8)
                    assert len(requests) == requests_while_down, requests
                    assert not (root / "data/routing-health.json").exists(), "outage penalized account health"
                    proxy = start_endpoint(port, "proxy", requests)
                    if action == "manual":
                        client.send("retry_egress", 4)
                        client.until(lambda event: event == {"type": "ack", "id": 4}, 2)
                client.done(3, start, 3 if action == "manual" else 20)
                waits = [e for e in client.observed[start:] if e.get("phase") == WAIT]
                assert len(waits) == int(action != "optional"), waits
                assert len(requests) == requests_while_down + 1, requests
                assert requests[-1][:2] == ("direct" if action == "optional" else "proxy", MODEL), requests
                assert not (root / "data/routing-health.json").exists(), "outage penalized account health"
                print(f"PASS {label}: {requests}", flush=True)
            finally:
                if client:
                    client.close()
                daemon.terminate()
                daemon.wait(timeout=10)
                if proxy:
                    stop_endpoint(proxy)
                stop_endpoint(origin)
                (evidence / f"{label}.requests.json").write_text(json.dumps(requests, indent=2))


if __name__ == "__main__":
    binary = Path(sys.argv[1]).resolve(strict=True)
    evidence = Path(sys.argv[2]).resolve()
    evidence.mkdir(mode=0o700)
    (evidence / "version.txt").write_bytes(subprocess.check_output([binary, "--no-update", "--version"]))
    cases = [("off", "auto"), ("auto", "auto"), ("auto", "manual"), ("off", "optional"), ("off", "midstream")]
    if len(sys.argv) > 3:
        cases = [case for case in cases if "-".join(case) == sys.argv[3]]
        assert cases, f"unknown case: {sys.argv[3]}"
    for mode, action in cases:
        prove(binary, evidence, mode, action)
