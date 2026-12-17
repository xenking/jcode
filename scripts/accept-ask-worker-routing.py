#!/usr/bin/env python3
"""Isolated acceptance: a headless worker's ask waits for a person, however long.

Run with the freshly built jcode binary. A worker is spawned from a root session;
its fake model asks a question. With no client attached the ask stays pending
(nothing answers it), a client attaching to the root is shown the card, its
answer resumes the worker, and a forced daemon exec reload while the ask is
pending brings the card back on the next client. No real provider, shared
daemon or user sessions are used.

Pass --open-wait to instead test an attached worker and coordinator, with the
coordinator woken to list the worker's open ask before answering it.
"""
import json
import os
import pathlib
import runpy
import subprocess
import sys
import tempfile
import threading
import time
from http.server import ThreadingHTTPServer

fixture = runpy.run_path(str(pathlib.Path(__file__).with_name("accept-ask-reload.py")))
Client = fixture["Client"]
BaseProvider = fixture["Provider"]


class Provider(BaseProvider):
    requests = []

    def completion(self, messages):
        text = json.dumps(messages)
        worker = "WORKER-TASK" in text
        has_result = any(m.get("role") == "tool" for m in messages)
        if worker and not has_result:
            args = {"intent": "fixture", "questions": [{"question": "Choose?", "options": [{"label": "Alpha (Recommended)"}, {"label": "Beta"}]}]}
            return tool_call("call-worker-ask", args)
        return {"role": "assistant", "content": "worker continued" if worker else "ok"}, "stop"

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["content-length"])))
        messages = request.get("messages", [])
        self.requests.append(messages)
        delta, finish = self.completion(messages)
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.end_headers()
        for choice in [{"index": 0, "delta": delta}, {"index": 0, "delta": {}, "finish_reason": finish}]:
            self.wfile.write(b"data: " + json.dumps({"id": "fake", "object": "chat.completion.chunk", "model": "fake-model", "choices": [choice]}).encode() + b"\n\n")
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()


def tool_call(call_id, args):
    return {"role": "assistant", "tool_calls": [{"index": 0, "id": call_id, "type": "function", "function": {"name": "ask", "arguments": json.dumps({"intent": "Test worker ask routing", **args})}}]}, "tool_calls"


def tool_json(content):
    if isinstance(content, str) and content.startswith("[tool timing: "):
        content = content.partition("] ")[2]
    try:
        return json.loads(content)
    except (TypeError, ValueError) as error:
        raise AssertionError(f"Expected a JSON tool result, got {content!r}") from error


class OpenWaitProvider(Provider):
    worker_may_ask = threading.Event()
    owner_list = None
    worker_answer = None

    def completion(self, messages):
        tools = {m.get("tool_call_id"): m.get("content") for m in messages if m.get("role") == "tool"}
        text = json.dumps(messages)
        if "WORKER-TASK" in text:
            if "call-worker-wait" in tools:
                type(self).worker_answer = tools["call-worker-wait"]
            elif "call-worker-open" in tools:
                request_id = tool_json(tools["call-worker-open"])["request_id"]
                return tool_call("call-worker-wait", {"action": "wait", "request_id": request_id})
            else:
                assert self.worker_may_ask.wait(30), "worker tab failed to attach"
                return tool_call("call-worker-open", {"action": "open", "questions": [{"question": "Choose?", "options": [{"label": "Alpha (Recommended)"}, {"label": "Beta"}]}]})
        elif "call-owner-list" in tools:
            type(self).owner_list = tool_json(tools["call-owner-list"])
        elif "opened ask" in text and "for the owner" in text:
            return tool_call("call-owner-list", {"action": "list"})
        return {"role": "assistant", "content": "ok"}, "stop"


def check_open_wait(sock, root, say):
    def until(client, predicate, timeout=30):
        deadline = time.monotonic() + timeout
        while (remaining := deadline - time.monotonic()) > 0:
            client.socket.settimeout(remaining)
            line = client.reader.readline()
            assert line, "daemon disconnected before expected event"
            event = json.loads(line)
            if predicate(event):
                return event
        raise TimeoutError("expected socket event did not arrive")

    def response(client, request_id, event_type):
        event = until(client, lambda e: e.get("id") == request_id and e.get("type") in (event_type, "error"))
        assert event["type"] == event_type, event
        return event

    def subscribe(client, target=None):
        client.send(type="subscribe", id=1, target_session_id=target, working_dir=str(root),
                    continue_on_disconnect=True, supports_applets=True, supports_user_response=True)
        session_id = until(client, lambda e: e.get("type") == "session")["session_id"]
        response(client, 1, "done")
        return session_id

    def wait_for(read, label):
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            value = read()
            if value is not None:
                return value
            time.sleep(0.1)
        raise AssertionError(label)

    owner, worker = Client(sock), Client(sock)
    try:
        rootid = subscribe(owner)
        owner.send(type="comm_spawn", id=2, session_id=rootid, working_dir=str(root),
                   initial_message="WORKER-TASK ask the owner", label="asker", spawn_mode="headless", isolation="shared")
        workerid = response(owner, 2, "comm_spawn_response")["new_session_id"]
        assert subscribe(worker, workerid) == workerid
        OpenWaitProvider.worker_may_ask.set()
        try:
            card = until(owner, lambda e: e.get("type") == "ask_user_request")
        except TimeoutError as error:
            try:
                card = until(worker, lambda e: e.get("type") == "ask_user_request", timeout=3)
            except TimeoutError:
                raise AssertionError("neither tab received the worker ask") from error
            diagnosis = f"worker tab received {card['request_id']} instead of the owner tab"
            say(f"FAIL: {diagnosis}")
            raise AssertionError(diagnosis) from error
        assert card["tool_call_id"] == "call-worker-open", card
        request_id = card["request_id"]
        say(f"PASS: Desktop-capable coordinator client received {request_id} while worker tab was attached")

        def wait_started(event):
            assert event["type"] != "ask_user_request", "worker tab also received the owner card"
            return event["type"] == "tool_exec" and event.get("id") == "call-worker-wait"

        until(worker, wait_started)
        pending = wait_for(lambda: OpenWaitProvider.owner_list, "coordinator did not wake and run ask list")
        assert any(p["request_id"] == request_id and p["requester_session_id"] == workerid for p in pending["pending"]), pending
        say(f"PASS: coordinator woke and ask list returned {request_id} from {workerid}")

        owner.send(type="comm_status", id=3, session_id=rootid, target_session=workerid)
        status = response(owner, 3, "comm_status_response")["snapshot"]
        assert status["status"] == "waiting_on_owner" and request_id in status["detail"], status
        owner.send(type="comm_list", id=6, session_id=rootid)
        members = response(owner, 6, "comm_members")["members"]
        assert any(m["session_id"] == workerid and m["status"] == "waiting_on_owner" and request_id in m["detail"] for m in members), members
        owner.send(type="comm_await_members", id=4, session_id=rootid, session_ids=[workerid],
                   target_status=["ready"], timeout_secs=60, background=False)
        blocked = response(owner, 4, "comm_await_members_response")
        assert not blocked["completed"] and request_id in blocked["summary"], blocked
        assert blocked["members"][0]["status"] == "waiting_on_owner", blocked
        say(f"PASS: swarm list, status, and blocking await reported waiting_on_owner for {request_id}")

        owner.send(type="ask_user_response", id=5, request_id=request_id, response={"answers": [{"selected": ["Beta"]}]})
        response(owner, 5, "done")
        answer = wait_for(lambda: OpenWaitProvider.worker_answer, "worker wait never returned")
        assert "Beta" in answer, answer
        say("PASS: owner answered Beta in coordinator tab and the worker's ask wait returned Beta")
    finally:
        OpenWaitProvider.worker_may_ask.set()
        worker.close()
        owner.close()


def main(binary, out, open_wait=False):
    out = pathlib.Path(out)
    out.mkdir(parents=True, exist_ok=True)
    log = (out / "proof.log").open("w")

    def say(line):
        print(line)
        log.write(line + "\n")
        log.flush()

    provider = ThreadingHTTPServer(("127.0.0.1", 0), OpenWaitProvider if open_wait else Provider)
    threading.Thread(target=provider.serve_forever, daemon=True).start()
    with tempfile.TemporaryDirectory(prefix="jcode-askw-", dir="/tmp") as temp:
        root = pathlib.Path(temp).resolve()
        home, runtime, jcode = (root / name for name in ("home", "run", "jcode"))
        for path in (home, runtime, jcode):
            path.mkdir()
        sock = str(runtime / "j.sock")
        env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "HOME": str(home), "USER": "test", "TERM": "xterm-256color", "TMPDIR": str(runtime), "XDG_RUNTIME_DIR": str(runtime), "JCODE_HOME": str(jcode), "JCODE_RUNTIME_DIR": str(runtime), "JCODE_SOCKET": sock, "JCODE_OPENAI_COMPAT_API_BASE": f"http://127.0.0.1:{provider.server_port}/v1", "OPENAI_COMPAT_API_KEY": "fixture-only", "JCODE_OPENAI_COMPAT_DEFAULT_MODEL": "fake-model", "JCODE_NO_TELEMETRY": "1", "JCODE_TELEMETRY": "off", "JCODE_NO_AUTO_UPDATE": "1"}
        if open_wait:
            env["JCODE_TEST_SESSION"] = "1"
        base = [str(pathlib.Path(binary).resolve()), "--no-update", "--no-selfdev", "--socket", sock, "--provider", "openai-compatible", "--model", "fake-model"]

        def cli(*args):
            result = subprocess.run(base + list(args), env=env, cwd=root, capture_output=True, text=True, timeout=60)
            if result.returncode:
                raise AssertionError(f"{args}: {result.stdout} {result.stderr}")
            return result

        try:
            if open_wait:
                subprocess.run(["git", "init", "-q"], env=env, cwd=root, check=True)
            cli("server", "start", "--json")
            if open_wait:
                check_open_wait(sock, root, say)
                return
            # The root session attaches, spawns a headless worker, then detaches.
            first = Client(sock)
            first.send(type="subscribe", id=1, working_dir=str(root), continue_on_disconnect=True)
            rootid = first.until(lambda e: e.get("type") == "session")["session_id"]
            first.until(lambda e: e.get("type") == "done" and e.get("id") == 1)
            first.send(type="comm_spawn", id=2, session_id=rootid, working_dir=str(root), initial_message="WORKER-TASK ask the owner", label="asker")
            first.until(lambda e: e.get("type") in ("comm_spawn_response", "done") and e.get("id") == 2)
            first.close()
            say(f"root={rootid} worker spawned; root client detached")
            time.sleep(6)
            asks = [m for m in Provider.requests if "WORKER-TASK" in json.dumps(m)]
            assert asks, "the worker never reached the model"
            say("1. no client attached: worker asked and is parked; waiting 20s with nobody to answer")
            time.sleep(20)
            worker_calls = [m for m in Provider.requests if "WORKER-TASK" in json.dumps(m)]
            assert not any(any(x.get("role") == "tool" for x in m) for m in worker_calls), "something answered for the owner"
            say("   PASS: worker stayed pending, no tool result was ever produced")

            second = Client(sock)
            second.send(type="subscribe", id=3, target_session_id=rootid, working_dir=str(root), continue_on_disconnect=True)
            card = second.until(lambda e: e.get("type") == "ask_user_request")
            assert card["tool_call_id"] == "call-worker-ask" and "Worker" in card["questions"][0]["question"], card
            say(f"2. root client attached: card appeared: {card['questions'][0]['question']!r}")
            second.close()
            say("3. client detached again; forcing a daemon exec reload while the ask is pending")
            # The CLI gives up waiting for the handoff before a daemon that drains a
            # parked worker is ready, so only the request matters; readiness is
            # proven by a client getting the card from the new process.
            reload = subprocess.run(base + ["server", "reload", "--force", "--json"], env=env, cwd=root, capture_output=True, text=True, timeout=240)
            say(f"   reload exit={reload.returncode}")
            deadline = time.time() + 180
            while True:
                try:
                    third = Client(sock)
                    third.send(type="subscribe", id=4, target_session_id=rootid, working_dir=str(root), continue_on_disconnect=True)
                    card = third.until(lambda e: e.get("type") == "ask_user_request")
                    break
                except (OSError, AssertionError):
                    assert time.time() < deadline, "the card never reappeared after reload"
                    time.sleep(2)
            assert card["tool_call_id"] == "call-worker-ask", card
            say("   PASS: after reload the card reappeared on the root client")
            third.send(type="ask_user_response", id=5, request_id=card["request_id"], response={"answers": [{"selected": ["Beta"]}]})
            third.until(lambda e: e.get("type") == "done" and e.get("id") == 5)
            deadline = time.time() + 30
            while time.time() < deadline:
                done = [m for m in Provider.requests if "WORKER-TASK" in json.dumps(m) and any(x.get("role") == "tool" and "Beta" in str(x.get("content")) for x in m)]
                if done:
                    break
                time.sleep(0.5)
            assert done, "the worker did not continue with the answer"
            say("4. answered Beta: worker continued with the owner's answer in its next model request")
            say("PASS")
        finally:
            subprocess.run(base + ["server", "stop", "--force", "--json"], env=env, cwd=root, capture_output=True, text=True, timeout=60)
            provider.shutdown()
            for path in (jcode / "logs").glob("*.log") if (jcode / "logs").exists() else []:
                (out / path.name).write_text(path.read_text(errors="replace"))


if __name__ == "__main__":
    if sys.argv[3:] not in ([], ["--open-wait"]) or len(sys.argv) < 3:
        raise SystemExit(f"usage: {sys.argv[0]} /path/to/jcode /tmp/w5-ask-proof [--open-wait]")
    main(sys.argv[1], sys.argv[2], open_wait=len(sys.argv) == 4)
