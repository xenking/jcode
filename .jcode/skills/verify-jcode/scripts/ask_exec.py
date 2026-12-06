"""Drive an owner decision through a private daemon exec."""

import json
import shutil
import socket
import sys
import time
from contextlib import contextmanager


POINTS = ("before-freeze", "during-drain", "after-save", "successor")
SCENARIOS = ("open", "wait", "approval", "approval-deny", "approval-always-tool", "approval-always-server")


def prepare_approval(root, repo):
    (root / "data/mcp.json").write_text(json.dumps({"servers": {"approval_fixture": {
        "command": sys.executable,
        "args": [str(repo / "scripts/fake_mcp_approval_server.py"), str(root / "approval-receipts")],
        "approval": "annotations",
    }}}))


@contextmanager
def client(harness, session_id=None):
    with socket.socket(socket.AF_UNIX) as connection:
        connection.settimeout(15)
        connection.connect(str(harness.root / "app.sock"))
        with connection.makefile("rwb") as wire:
            def send(**frame):
                harness.event(action="card-protocol", frame=frame)
                wire.write((json.dumps(frame) + "\n").encode())
                wire.flush()

            def receive(*types, id=None):
                for line in wire:
                    event = json.loads(line)
                    if event.get("type") in types and (id is None or event.get("id") == id):
                        return event
                raise RuntimeError(f"Daemon disconnected while waiting for {types}, id={id}")

            target = {"target_session_id": session_id} if session_id else {}
            send(type="subscribe", id=1, working_dir=str(harness.root / "workspace"),
                 continue_on_disconnect=True, **target)
            sid = receive("session")["session_id"]
            receive("done", id=1)
            if session_id and sid != session_id:
                raise RuntimeError(f"Expected to attach to {session_id}, got {sid}")
            yield sid, send, receive


def verify(harness, point, token, label, wait_for, load_persisted, dump, require, *, scenario="open"):
    old_id = harness.debug("server:info")["id"]
    daemon_pid = harness.state["processes"]["server"]["pid"]
    control = harness.root / "control"
    start = len(harness.records())
    gates = []
    approval = scenario.startswith("approval")
    deny = scenario == "approval-deny"
    choice = {
        "approval": "Allow once",
        "approval-deny": "Deny",
        "approval-always-tool": "Always allow this tool",
        "approval-always-server": "Always allow every tool on this server",
    }.get(scenario, "SQLite")
    prompt = {
        "open": "Open a decision card for acceptance.",
        "wait": "[e2e:reload-ask-wait]",
    }.get(scenario, f"[e2e:approval:{token}:1]")
    trace = None

    def arm(name):
        for suffix in ("reached", "release"):
            marker(name, suffix).unlink(missing_ok=True)
        marker(name, "arm").touch()
        gates.append(name)

    def marker(name, suffix):
        return control / (name + "." + suffix)

    def reached(name):
        wait_for(marker(name, "reached").is_file, f"old daemon at {name}", 10)
        harness.event(action="card-exec-gate-reached", gate=name)

    def was_replaced():
        try:
            successor = harness.debug("server:info")["id"]
            return successor if successor != old_id else None
        except (OSError, ValueError, RuntimeError):
            return None

    def answer(send, receive, id=3):
        send(type="ask_user_response", id=id, request_id=card["request_id"],
             response={"answers": [{"selected": [choice]}], "revision": card["revision"]})
        return receive("done", "ask_answer_rejected", id=id)

    def exec_reload():
        return harness.debug("reload:verify-boundary", private_exec=True)["request_id"]

    def active_wait(sid):
        activity = harness.debug("server:turn_activity")["activity"]
        return next((row for row in activity["sessions"] if row["session_id"] == sid
                     and row["active"] and row["phase"] in (
                         {"ask_blocked", "in_tool"} if approval else {"ask_blocked"})), None)

    try:
        with client(harness) as (sid, send, receive):
            send(type="message", id=2, content=f"{token} {prompt}")
            card = receive("ask_user_request")
            if scenario == "open":
                receive("done", id=2)
            else:
                harness.event(action="card-turn-active", activity=wait_for(
                    lambda: active_wait(sid), "turn waiting on the owner's decision", 10))
            reply = None
            if point != "successor" and scenario == "open":
                arm("answer-bus")
            if point in ("during-drain", "after-save"):
                arm(point)
            if point == "before-freeze":
                reply = answer(send, receive)
                if scenario == "open":
                    reached("answer-bus")
            reload_id = exec_reload()
            trace = harness.root / "data/reload-traces" / (reload_id + ".jsonl")
            if point in ("during-drain", "after-save"):
                reached(point)
                reply = answer(send, receive)
                if scenario == "open":
                    reached("answer-bus")
                marker(point, "release").touch()
            successor = wait_for(was_replaced, "replacement daemon", 25)

        wait_for(lambda: '"phase":"socket_ready"' in trace.read_text(), "socket-ready trace", 10)
        phases = [json.loads(line) for line in trace.read_text().splitlines()]
        require(any(e["phase"] == "exec_start" and e["pid"] == daemon_pid for e in phases)
                and any(e["phase"] == "socket_ready" and e["pid"] == daemon_pid for e in phases),
                "The replacement did not exec under the original PID")

        def observations():
            marker = {"open": f"[Open decision card {card['request_id']} answered]",
                      "wait": "SQLite", "approval-deny": "was denied by the user"}.get(
                          scenario, f"receipt {token}-0")
            provider_count = sum(
                marker in str(message.get("content")) and (
                    choice in str(message.get("content")) if scenario == "open" else message.get("role") == "tool"
                ) for request in harness.records()[start:] for message in request["messages"]
            )
            saved = load_persisted(harness.root / "data/sessions" / f"{sid}.json")
            if scenario == "open":
                transcript_count = sum(marker in json.dumps(message) for message in saved["messages"])
            else:
                transcript_count = sum(block.get("type") == "tool_result" and marker in block.get("content", "")
                                       for message in saved["messages"] for block in message["content"])
            return provider_count, transcript_count

        with client(harness, sid) as (_, send, receive):
            if point == "successor":
                reply = answer(send, receive)
            duplicate = answer(send, receive, id=4)

            until = time.monotonic() + 7
            provider_count, transcript_count = observations()
            while not (provider_count and transcript_count) and time.monotonic() < until:
                time.sleep(0.05)
                provider_count, transcript_count = observations()
            # Allow another replay tick before asserting no duplicate.
            if provider_count:
                time.sleep(1.2)
                provider_count, transcript_count = observations()
        detail = {"point": point, "scenario": scenario, "ack": reply, "duplicate": duplicate, "card": card,
                  "provider_requests": provider_count, "transcript_count": transcript_count,
                  "daemon_pid": daemon_pid, "previous_server_id": old_id, "server_id": successor,
                  "session_id": sid, "reload_id": reload_id}
        if approval:
            receipts = harness.root / "approval-receipts"
            detail["effects"] = receipts.read_text().splitlines() if receipts.exists() else []
        dump(harness.evidence / f"{label}-delivery.json", detail)
        require(reply["type"] == "done" and duplicate.get("reason") == "not_pending"
                and provider_count == transcript_count == 1
                and (not approval or detail["effects"] == ([] if deny else [f"{token}-0"])),
                f"Decision delivery failed: {detail}")
        return detail
    finally:
        if trace is not None and trace.is_file():
            shutil.copy2(trace, harness.evidence / f"{label}-exec.jsonl")
        for name in gates:
            marker(name, "release").touch()
            marker(name, "arm").unlink(missing_ok=True)
