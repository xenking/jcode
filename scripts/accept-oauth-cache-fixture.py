#!/usr/bin/env python3
"""Run an isolated OAuth Responses daemon against a synthetic local SSE provider.

Build: justrust build --bin jcode --features jcode-provider-openai-runtime/loopback-fixture
Run: python3 scripts/accept-oauth-cache-fixture.py /path/to/binary [--native|--snap]
All token usage numbers are synthetic. The prefix check is byte-structure based,
not a claim about the real provider's cache or tokenization.
"""
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

Client = runpy.run_path(str(Path(__file__).with_name("accept-ask-reload.py")))["Client"]
MODEL = "gpt-6.2-sol"

class Provider(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_CONNECT(self):
        self.send_error(403)

    def do_POST(self):
        if not self.path.endswith("/responses"):
            self.server.errors.append("unexpected provider route")
            self.send_error(403)
            return
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if "LOCAL_OAUTH_WORKER_FIXTURE" in json.dumps(request.get("input", [])):
            self.server.worker_started.set()
            if not self.server.release_worker.wait(timeout=30):
                self.server.errors.append("worker fixture timed out")
                self.send_error(500)
                return
            events = [
                {"type": "response.created", "response": {"id": "resp_worker"}},
                {"type": "response.output_text.delta", "delta": "Synthetic worker report."},
                {"type": "response.completed", "response": {"id": "resp_worker", "status": "completed", "output": [], "usage": {"input_tokens": 100, "input_tokens_details": {"cached_tokens": 0}, "output_tokens": 4}}},
            ]
            body = "".join("data: " + json.dumps(e) + "\n\n" for e in events).encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        with self.server.lock:
            self.server.requests.append(request)
            index = len(self.server.requests)
        call = {"type": "function_call", "id": f"fc_{index}", "status": "completed", "call_id": f"call_{index}", "name": "read", "arguments": json.dumps({"file_path": str(self.server.fixture), "intent": "Read local fixture"})}
        events = [{"type": "response.created", "response": {"id": f"resp_{index}"}}]
        compact = {"type": "compaction", "id": "cmp_synthetic", "encrypted_content": "opaque-synthetic-native-checkpoint"}
        if self.server.native and index == 1:
            events.append({"type": "response.output_item.done", "item": compact})
        miss_start = 4 if self.server.native else 3
        if index < miss_start + 3 or (self.server.snap and index <= 10):
            events.append({"type": "response.output_item.done", "item": call})
            output = ([compact] if self.server.native and index == 1 else []) + [call]
        else:
            events.append({"type": "response.output_text.delta", "delta": "Fixture complete."})
            output = []
        hit_index = miss_start - 1
        if index < hit_index:
            total, cached = 1000, 0
        elif index == hit_index:
            previous_request = self.server.requests[index - 2]
            previous = previous_request["input"]
            stable_fields = ("model", "instructions", "tools", "reasoning", "prompt_cache_key")
            if (request["input"][:len(previous)] != previous or
                    any(request.get(field) != previous_request.get(field) for field in stable_fields)):
                self.server.errors.append("cache-hit request does not preserve the previous input prefix")
                self.send_error(500, "synthetic cache prefix mismatch")
                return
            total, cached = 200000, 195000
        else:
            total, cached = 200000, 130721
        events.append({"type": "response.completed", "response": {"id": f"resp_{index}", "status": "completed", "output": output, "usage": {"input_tokens": total, "input_tokens_details": {"cached_tokens": cached}, "output_tokens": 10}}})
        body = "".join("data: " + json.dumps(e) + "\n\n" for e in events).encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def main(binary, native, snap):
    with tempfile.TemporaryDirectory(prefix="jcode-oauth-fixture-") as temp:
        root = Path(temp).resolve()
        home, runtime, history = (root / name for name in ("home", "run", "history"))
        for path in (home, runtime, history):
            path.mkdir(mode=0o700)
        fixture = root / "fixture.txt"
        fixture.write_text("Synthetic fixture only.\n")
        auth = history / "openai-auth.json"
        auth.write_text(json.dumps({"openai_accounts": [{"label": "openai-1", "access_token": "synthetic-access", "refresh_token": "synthetic-refresh", "account_id": "synthetic-account", "expires_at": 4102444800000}], "active_openai_account": "openai-1"}))
        auth.chmod(0o600)
        if snap:
            (history / "config.toml").write_text('[compaction]\nsnapcompact = true\nmax_context_tokens = 150000\nsnapcompact_decisions_model = "off"\n')
        sock = str(runtime / "server.sock")
        with ThreadingHTTPServer(("127.0.0.1", 0), Provider) as provider:
            provider.fixture = fixture
            provider.native = native
            provider.snap = snap
            provider.requests = []
            provider.errors = []
            provider.worker_started = threading.Event()
            provider.release_worker = threading.Event()
            provider.lock = threading.Lock()
            threading.Thread(target=provider.serve_forever, daemon=True).start()
            env = dict(RUST_MIN_STACK="33554432", PATH=os.environ.get("PATH", "/usr/bin:/bin"), HOME=str(home), USER="test", TMPDIR=str(runtime), XDG_RUNTIME_DIR=str(runtime), JCODE_RUNTIME_DIR=str(runtime), JCODE_HOME=str(history), JCODE_SOCKET=sock, JCODE_TEST_SESSION="1", JCODE_NO_TELEMETRY="1", JCODE_NO_AUTO_UPDATE="1", JCODE_TEST_OPENAI_OAUTH_BASE=f"http://127.0.0.1:{provider.server_port}/v1", JCODE_OPENAI_TRANSPORT="https", JCODE_OPENAI_PREWARM="0", HTTPS_PROXY="http://127.0.0.1:1", HTTP_PROXY="http://127.0.0.1:1", ALL_PROXY="http://127.0.0.1:1", NO_PROXY="127.0.0.1,localhost")
            base = [str(Path(binary).resolve()), "--no-update", "--no-selfdev", "--provider", "openai", "--model", MODEL]
            daemon = None
            def start():
                nonlocal daemon
                with (root / "daemon.log").open("ab") as log:
                    daemon = subprocess.Popen(base + ["serve", "--socket", sock], env=env, cwd=root, stdin=subprocess.DEVNULL, stdout=log, stderr=log)
                for _ in range(200):
                    if daemon.poll() is not None:
                        raise AssertionError((root / "daemon.log").read_text())
                    if Path(sock).exists():
                        try:
                            return Client(sock)
                        except ConnectionRefusedError:
                            pass
                    time.sleep(0.05)
                raise AssertionError("daemon did not start")

            def stop():
                if daemon and daemon.poll() is None:
                    daemon.terminate()
                    try:
                        daemon.wait(timeout=15)
                    except subprocess.TimeoutExpired:
                        daemon.kill()
                        daemon.wait(timeout=5)
                Path(sock).unlink(missing_ok=True)

            def attach(client, session=None):
                client.send(type="subscribe", id=1, target_session_id=session, working_dir=str(root), continue_on_disconnect=True)
                attached = client.until(lambda e: e.get("type") == "session")["session_id"]
                client.until(lambda e: e.get("type") == "done" and e.get("id") == 1)
                assert session is None or attached == session
                return attached

            def command(client, identifier, arg):
                for attempt in range(50):
                    request_id = identifier * 100 + attempt
                    client.send(type="runtime_command", id=request_id, command="cache", args=[arg])
                    event = client.until(lambda e: e.get("id") == request_id and e.get("type") in ("error", "runtime_command_result"))
                    if event["type"] == "runtime_command_result":
                        return event["data"]
                    if "Session is busy" not in event.get("message", ""):
                        raise AssertionError(event)
                    time.sleep(0.1)
                raise AssertionError("cache command remained busy")

            def message(client, identifier, text, **options):
                client.send(type="message", id=identifier, content=text, **options)
                return client.until(lambda e: e.get("id") == identifier and e.get("type") in ("error", "done"))

            try:
                client = start()
                try:
                    session = attach(client)
                    if snap or native:
                        client.send(type="comm_spawn", id=11, session_id=session, working_dir=str(root), label="synthetic-cache-worker", spawn_mode="headless", initial_message="LOCAL_OAUTH_WORKER_FIXTURE")
                        spawned = client.until(lambda e: e.get("id") == 11 and e.get("type") in ("comm_spawn_response", "error"))
                        assert spawned["type"] == "comm_spawn_response", spawned
                        worker = spawned["new_session_id"]
                        assert provider.worker_started.wait(timeout=20), "worker never reached fixture"
                    prompt = "Read fixture.txt and continue." + (" synthetic-archived-evidence-abcdefghijklmnopqrstuvwxyz-0123456789" * 5000 if snap else "")
                    result = message(client, 2, prompt)
                    assert result["type"] == "error" and "Paused by cache protection" in result["message"], result
                    expected = 6 if native else 5
                    assert len(provider.requests) == expected
                    assert not provider.errors, provider.errors
                    assert all(req["model"] == MODEL for req in provider.requests)
                    assert all(req["prompt_cache_key"] == provider.requests[0]["prompt_cache_key"] for req in provider.requests)
                    assert all(any(item.get("type") == "function_call_output" for item in req["input"]) for req in provider.requests[1:])
                    pause = command(client, 3, "status")["cache_pause"]
                    if snap:
                        client.send(type="compact", id=8)
                        client.until(lambda e: e.get("type") == "compact_result" and e.get("id") == 8)
                        compact_result = client.until(lambda e: e.get("type") == "compaction_started" or (e.get("type") == "compact_result" and e.get("id") == 0))
                        assert compact_result["type"] == "compaction_started", compact_result
                        client.socket.settimeout(45)
                        compacted = client.until(lambda e: e.get("type") == "compaction")
                        assert compacted.get("method") == "snapcompact", compacted
                        client.socket.settimeout(20)
                    if snap or native:
                        provider.release_worker.set()
                        client.send(type="comm_await_members", id=12, session_id=session, session_ids=[worker], mode="all", target_status=["ready"], timeout_secs=15, background=False, notify=True, wake=True)
                        awaited = client.until(lambda e: e.get("id") == 12 and e.get("type") in ("comm_await_members_response", "error"))
                        assert awaited["type"] == "comm_await_members_response", awaited
                        assert "Synthetic worker report." in json.dumps(awaited), awaited
                        assert command(client, 13, "status")["cache_pause"] == pause
                        assert len(provider.requests) == expected, "worker callback bypassed cache protection"
                    client.send(type="cancel", id=4)
                    client.until(lambda e: e.get("type") == "interrupted")
                finally:
                    client.close()
                stop()
                assert len(provider.requests) == expected, "worker wake sent a request before restart"
                client = start()
                try:
                    attach(client, session)
                    assert command(client, 5, "status")["cache_pause"] == pause
                    blocked = message(client, 6, "Blocked before explicit resume.")
                    assert blocked["type"] == "error" and "Paused by cache protection" in blocked["message"], blocked
                    assert len(provider.requests) == expected
                    result = message(client, 7, "Continue explicitly.", resume_cache_pause=True)
                    if snap:
                        assert result["type"] == "error" and "Paused by cache protection" in result["message"], result
                        assert 3 <= len(provider.requests) - expected <= 5
                        after_snap = len(provider.requests)
                        second_pause = command(client, 9, "status")["cache_pause"]
                        assert second_pause["requests"] == 3, second_pause
                        blocked_again = message(client, 10, "Blocked after SnapCompact miss.")
                        assert blocked_again["type"] == "error" and "Paused by cache protection" in blocked_again["message"], blocked_again
                        assert len(provider.requests) == after_snap
                    else:
                        assert result["type"] == "done", result
                        assert len(provider.requests) == expected + 1
                    assert not provider.errors, provider.errors
                    if native:
                        for request in [provider.requests[1], provider.requests[-1]]:
                            assert any(item.get("type") == "compaction" and item.get("encrypted_content") == "opaque-synthetic-native-checkpoint" for item in request["input"]), request["input"]
                    if snap:
                        for request in provider.requests[expected:]:
                            assert "input_image" in json.dumps(request["input"]), "SnapCompact archive missing after restart"
                        assert all(any(item.get("type") == "function_call_output" for item in request["input"]) for request in provider.requests[expected + 1:])
                    print(json.dumps({"result": "PASS", "native": native, "snapcompact": snap, "synthetic_cache_hit_request": 3 if native else 2, "requests_before_resume": expected, "requests_after_resume": len(provider.requests), "synthetic_uncached_input": pause["uncached_input"]}))
                finally:
                    client.close()
            except Exception:
                print((root / "daemon.log").read_text()[-12000:], file=sys.stderr)
                for path in (history / "logs").glob("jcode-*.log"):
                    print(path.read_text()[-12000:], file=sys.stderr)
                raise
            finally:
                provider.release_worker.set()
                stop()
                provider.shutdown()

if __name__ == "__main__":
    if len(sys.argv) not in (2, 3) or (len(sys.argv) == 3 and sys.argv[2] not in ("--native", "--snap")):
        raise SystemExit(f"usage: {sys.argv[0]} /path/to/fixture-jcode [--native|--snap]")
    main(sys.argv[1], len(sys.argv) == 3 and sys.argv[2] == "--native", len(sys.argv) == 3 and sys.argv[2] == "--snap")
