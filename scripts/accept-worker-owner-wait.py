#!/usr/bin/env python3
"""Check a guarded worker, its coordinator, and the owner's card on a private daemon."""

import argparse
import importlib.util
import json
import pathlib
import subprocess
import tempfile
import time


spec = importlib.util.spec_from_file_location(
    "typed_fixture", pathlib.Path(__file__).with_name("accept-mcp-typed.py")
)
fixture = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fixture)


def role_provider(self):
    request = json.loads(self.rfile.read(int(self.headers["content-length"])))
    messages = request["messages"]
    last = messages[-1]
    content = last.get("content") or ""
    if isinstance(content, list):
        content = "\n".join(part.get("text", "") for part in content)
    tool = None
    if last["role"] == "user" and request.get("tools"):
        if "Only the owner can approve" in content:
            self.requests.append({"wake": content})
            tool = ("ask", {"action": "list", "intent": "Inspect the pending owner approval"})
        elif "PROBE-ASK-LIST" in content:
            tool = ("ask", {"action": "list", "intent": "Verify the answered card is no longer pending"})
        else:
            for label in ("quick", "slow"):
                if f"SPAWN-{label}" in content:
                    tool = ("swarm", {"action": "spawn", "isolation": "shared", "label": label,
                                      "spawn_mode": "headless", "prompt": f"GUARDED-{label}",
                                      "intent": "Verify an isolated worker approval"})
                elif f"GUARDED-{label}" in content:
                    tool = ("bash", {"command": f"printf guarded > {label}-marker\n# guarded test",
                                     "justification": "Verify that only the owner authorizes the test command",
                                     "intent": "Write the approved test receipt"})
    if tool is None:
        delta, finish = {"role": "assistant", "content": "Fixture done"}, "stop"
    else:
        name, arguments = tool
        call = {"index": 0, "id": f"call-{name}-{len(messages)}", "type": "function",
                "function": {"name": name, "arguments": json.dumps(arguments)}}
        delta, finish = {"role": "assistant", "tool_calls": [call]}, "tool_calls"
    self.send_response(200)
    self.send_header("content-type", "text/event-stream")
    self.end_headers()
    for choice in ({"index": 0, "delta": delta}, {"index": 0, "delta": {}, "finish_reason": finish}):
        chunk = {"id": "fake", "object": "chat.completion.chunk", "model": "fake-model", "choices": [choice]}
        self.wfile.write(b"data: " + json.dumps(chunk).encode() + b"\n\n")
    self.wfile.write(b"data: [DONE]\n\n")


def verify(run, client, work):
    def done(id):
        def matches(event):
            return event.get("type") in ("done", "error") and event.get("id") == id

        return next((event for event in client.seen if matches(event)), None) or client.until(matches, f"request {id}")

    def card(label):
        client.send(type="message", id=10 if label == "quick" else 20, content=f"SPAWN-{label}")
        return client.until(lambda event: event.get("type") == "ask_user_request"
                            and event.get("kind") == "hook_approval", f"{label} card")

    def ask_result():
        return client.until(lambda event: event.get("type") == "tool_done"
                            and event.get("name") == "ask", "ask list output")["output"]

    client.send(type="subscribe", id=1, working_dir=str(work), client_name="jcode-desktop-panel/test")
    owner = client.until(lambda event: event.get("type") == "session", "coordinator session")["session_id"]
    assert done(1)["type"] == "done"

    quick = card("quick")
    client.send(type="ask_user_response", id=11, request_id=quick["request_id"],
                response={"answers": [{"selected": ["Allow once"]}]})
    fixture.wait_for(lambda: (work / "quick-marker").exists(), "quick guarded command ran")
    assert done(10)["type"] == "done"
    client.send(type="message", id=12, content="PROBE-ASK-LIST")
    assert '"pending":[]' in ask_result()
    assert done(12)["type"] == "done"

    slow = card("slow")
    client.send(type="comm_list", id=21, session_id=owner)
    members = client.until(lambda event: event.get("type") == "comm_members"
                           and event.get("id") == 21, "coordinator list")["members"]
    worker = next(member for member in members if member.get("task_label") == "slow")
    session = worker["session_id"]
    client.send(type="comm_status", id=22, session_id=owner, target_session=session)
    status = client.until(lambda event: event.get("type") == "comm_status_response"
                          and event.get("id") == 22, "coordinator status")["snapshot"]
    for entry in (worker, status):
        assert entry["status"] == "waiting_on_owner", entry
        detail = entry["detail"]
        assert "printf guarded > slow-marker" in detail and "since " in detail, entry
        assert "\n" not in detail, entry
        assert not (entry.get("activity") or {}).get("is_processing"), entry
    print(json.dumps({"worker_in_list": worker, "worker_status": status}, indent=2), flush=True)

    client.socket.settimeout(45)
    pending = ask_result()
    assert slow["request_id"] in pending and '"hook_approval"' in pending, pending
    assert quick["request_id"] not in pending, pending
    wakes = [request["wake"] for request in run.handler.requests if "wake" in request]
    assert len(wakes) == 1 and "slow-marker" in wakes[0] and "slow" in wakes[0], wakes
    print(json.dumps({"coordinator_wake": wakes[0], "ask_list": pending}, indent=2), flush=True)

    started = time.monotonic()
    client.socket.settimeout(5)
    client.send(type="comm_stop", id=23, session_id=owner, target_session=session)
    closed = client.until(lambda event: event.get("type") == "ask_closed"
                          and event.get("request_id") == slow["request_id"], "stopped card closed")
    assert done(23)["type"] == "done"
    assert not (work / "slow-marker").exists()
    print(json.dumps({"closed": closed, "stop_seconds": time.monotonic() - started}, indent=2), flush=True)
    return quick["request_id"], slow["request_id"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=pathlib.Path)
    parser.add_argument("--evidence", type=pathlib.Path, required=True)
    args = parser.parse_args()
    args.evidence.mkdir(parents=True, exist_ok=True)
    fixture.Provider.do_POST = role_provider
    with tempfile.TemporaryDirectory(prefix="jcode-owner-wait-", dir="/tmp") as directory:
        run = fixture.Run(args.binary, pathlib.Path(directory), "wait", {}, "")
        work = run.root / "work"
        client = None
        ids = ()
        try:
            subprocess.run(["git", "init", "-q"], cwd=work, env=run.env, check=True)
            hook = run.root / "hook"
            hook.write_text("""#!/bin/sh
case "$(cat)" in
  *'printf guarded > '*)
    echo '{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"ask"}}' ;;
esac
""")
            hook.chmod(0o700)
            (run.root / "jcode" / "config.toml").write_text(f"[hooks]\npre_tool = [{json.dumps(str(hook))}]\n")
            run.env["JCODE_WAKE_MODE"] = "internal"
            run.spawn("serve", "--socket", run.sock)
            fixture.wait_for(lambda: pathlib.Path(run.sock).is_socket(), "private daemon socket")
            client = fixture.Client(run.sock)
            ids = verify(run, client, work)
        finally:
            if client is not None:
                (args.evidence / "socket-events.json").write_text(json.dumps(client.seen, indent=2))
                client.close()
            run.stop()
            logs = list((run.root / "jcode" / "logs").glob("*.log")) + [run.root / "daemon.log"]
            log = "\n".join(path.read_text() for path in logs if path.exists())
            (args.evidence / "daemon.log").write_text(log)
        for id in ids:
            for event in ("started", "ended"):
                lines = [line for line in log.splitlines() if f"OWNER_WAIT event={event} " in line and id in line]
                assert len(lines) == 1, (event, id, lines)
                assert "kind=HookApproval" in lines[0] and "duration_ms=" in lines[0], lines
    print("PASS: coordinator status, list, wake and ask list; owner answer and Stop closed the cards")


if __name__ == "__main__":
    main()
