"""Drive an open decision through a private exec without releasing the old bus."""

import json
import shutil
import socket
import time
from contextlib import contextmanager


POINTS = ("before-freeze", "during-drain", "after-save", "successor")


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


def verify(harness, point, token, label, wait_for, load_persisted, dump, require):
    old_id = harness.debug("server:info")["id"]
    daemon_pid = harness.state["processes"]["server"]["pid"]
    control = harness.root / "control"
    start = len(harness.records())
    gates = []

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
             response={"answers": [{"selected": ["SQLite"]}], "revision": card["revision"]})
        return receive("done", "ask_answer_rejected", id=id)

    def exec_reload():
        return harness.debug("reload:verify-boundary", private_exec=True)["request_id"]

    try:
        with client(harness) as (sid, send, receive):
            send(type="message", id=2, content=f"{token} Open a decision card for acceptance.")
            card = receive("ask_user_request")
            receive("done", id=2)
            notice = f"[Open decision card {card['request_id']} answered]"
            reply = None
            if point != "successor":
                arm("answer-bus")
            if point in ("during-drain", "after-save"):
                arm(point)
            if point == "before-freeze":
                reply = answer(send, receive)
                reached("answer-bus")
            reload_id = exec_reload()
            if point in ("during-drain", "after-save"):
                reached(point)
                reply = answer(send, receive)
                reached("answer-bus")
                marker(point, "release").touch()
            successor = wait_for(was_replaced, "replacement daemon", 25)

        trace = harness.root / "data/reload-traces" / (reload_id + ".jsonl")
        wait_for(lambda: '"phase":"socket_ready"' in trace.read_text(), "socket-ready trace", 10)
        shutil.copy2(trace, harness.evidence / f"{label}-exec.jsonl")
        phases = [json.loads(line) for line in trace.read_text().splitlines()]
        require(any(e["phase"] == "exec_start" and e["pid"] == daemon_pid for e in phases)
                and any(e["phase"] == "socket_ready" and e["pid"] == daemon_pid for e in phases),
                "The replacement did not exec under the original PID")

        def observations():
            requests = [r for r in harness.records()[start:] if any(
                notice in str(message.get("content")) and "SQLite" in str(message.get("content"))
                for message in r["messages"])]
            saved = load_persisted(harness.root / "data/sessions" / f"{sid}.json")
            messages = [message for message in saved["messages"] if notice in json.dumps(message)]
            return len(requests), len(messages)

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
        detail = {"point": point, "ack": reply, "duplicate": duplicate, "card": card,
                  "provider_requests": provider_count, "transcript_count": transcript_count,
                  "daemon_pid": daemon_pid, "previous_server_id": old_id, "server_id": successor,
                  "session_id": sid, "reload_id": reload_id}
        dump(harness.evidence / f"{label}-delivery.json", detail)
        require(reply["type"] == "done" and duplicate.get("reason") == "not_pending"
                and provider_count == transcript_count == 1, f"Decision delivery failed: {detail}")
        return detail
    finally:
        for name in gates:
            marker(name, "release").touch()
            marker(name, "arm").unlink(missing_ok=True)
