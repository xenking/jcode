"""Drive an owner decision through a private daemon exec."""

import json
import shutil
import socket
import sys
import time
from contextlib import ExitStack, contextmanager


POINTS = ("before-freeze", "during-drain", "after-save", "successor")
SCENARIOS = ("open", "wait", "approval", "approval-deny", "approval-always-tool",
             "approval-always-server", "approval-shared-tool", "approval-shared-server",
             "approval-overlapping-grants", "approval-delayed-reconnect")
ATTACH_WAIT_SECS = 3


def prepare_approval(root, repo):
    (root / "data/mcp.json").write_text(json.dumps({"servers": {"approval_fixture": {
        "command": sys.executable,
        "args": [str(repo / "scripts/fake_mcp_approval_server.py"), str(root / "approval-receipts")],
        "approval": "annotations",
    }}}))


@contextmanager
def client(harness, session_id=None, *, owner=True):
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
                 client_name="jcode-desktop-panel" if owner else "verify-observer",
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
    overlapping = scenario == "approval-overlapping-grants"
    delayed = scenario == "approval-delayed-reconnect"
    shared = scenario.startswith("approval-shared-") or overlapping
    require(not overlapping or point == "after-save", "Overlapping grants require --point after-save")
    require(not delayed or point == "successor", "Delayed reconnect requires --point successor")
    choice = {
        "approval": "Allow once",
        "approval-deny": "Deny",
        "approval-always-tool": "Always allow this tool",
        "approval-always-server": "Always allow every tool on this server",
        "approval-overlapping-grants": "Always allow this tool",
        "approval-delayed-reconnect": "Allow once",
    }.get(scenario.replace("approval-shared-", "approval-always-"), "SQLite")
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

    def answer(send, receive, id=3, target=None, selected=choice):
        target = card if target is None else target
        send(type="ask_user_response", id=id, request_id=target["request_id"],
             response={"answers": [{"selected": [selected]}], "revision": target["revision"]})
        ack = receive("done", "ask_answer_rejected", id=id)
        harness.event(action="card-reply", frame=ack)
        return ack

    def exec_reload():
        return harness.debug("reload:verify-boundary", private_exec=True)["request_id"]

    def active_wait(sid, *, parked=False):
        activity = harness.debug("server:turn_activity")["activity"]
        return next((row for row in activity["sessions"] if row["session_id"] == sid
                     and row["active"] and row["phase"] in (
                         {"ask_blocked", "in_tool"} if approval and not parked else {"ask_blocked"})), None)

    try:
        with ExitStack() as clients:
            sid, send, receive = clients.enter_context(client(harness))
            send(type="message", id=2, content=f"{token} {prompt}")
            card = receive("ask_user_request")
            if scenario == "open":
                receive("done", id=2)
            else:
                harness.event(action="card-turn-active", activity=wait_for(
                    lambda: active_wait(sid), "turn waiting on the owner's decision", 10))
            if shared:
                peer, peer_send, peer_receive = clients.enter_context(client(harness))
                tool_suffix = ":other" if overlapping else ""
                peer_send(type="message", id=2, content=f"[e2e:approval:{token}_peer:1{tool_suffix}]")
                peer_card = peer_receive("ask_user_request")
                harness.event(action="card-turn-active", activity=wait_for(
                    lambda: active_wait(peer), "peer waiting on a matching approval", 10))
            reply = peer_reply = None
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
                if overlapping:
                    peer_reply = answer(peer_send, peer_receive, target=peer_card,
                                        selected="Always allow every tool on this server")
                if scenario == "open":
                    reached("answer-bus")
                marker(point, "release").touch()
            successor = wait_for(was_replaced, "replacement daemon", 25)

        wait_for(lambda: '"phase":"socket_ready"' in trace.read_text(), "socket-ready trace", 10)
        phases = [json.loads(line) for line in trace.read_text().splitlines()]
        require(any(e["phase"] == "exec_start" and e["pid"] == daemon_pid for e in phases)
                and any(e["phase"] == "socket_ready" and e["pid"] == daemon_pid for e in phases),
                "The replacement did not exec under the original PID")
        if delayed:
            with client(harness, sid, owner=False):
                harness.event(action="card-turn-active", activity=wait_for(
                    lambda: active_wait(sid, parked=True), "replacement parked on the approval", 10))
            time.sleep(ATTACH_WAIT_SECS + 1)

        def observations(session_id, receipt_token):
            marker = {"open": f"[Open decision card {card['request_id']} answered]",
                      "wait": "SQLite", "approval-deny": "was denied by the user"}.get(
                          scenario, f"receipt {receipt_token}-0")
            provider_count = sum(
                marker in str(message.get("content")) and (
                    choice in str(message.get("content")) if scenario == "open" else message.get("role") == "tool"
                ) for request in harness.records()[start:] for message in request["messages"]
            )
            saved = load_persisted(harness.root / "data/sessions" / f"{session_id}.json")
            if saved is None:
                return provider_count, 0
            if scenario == "open":
                transcript_count = sum(marker in json.dumps(message) for message in saved["messages"])
            else:
                transcript_count = sum(block.get("type") == "tool_result" and marker in block.get("content", "")
                                       for message in saved["messages"] for block in message["content"])
            return provider_count, transcript_count

        with ExitStack() as clients:
            _, send, receive = clients.enter_context(client(harness, sid))
            if shared:
                _, peer_send, peer_receive = clients.enter_context(client(harness, peer))
            if point == "successor":
                reply = answer(send, receive)
            duplicate = answer(send, receive, id=4)
            peer_duplicate = answer(peer_send, peer_receive, id=4, target=peer_card) if shared else None

            def counts():
                result = [observations(sid, token)]
                if shared:
                    result.append(observations(peer, token + "_peer"))
                return result

            until = time.monotonic() + 7
            deliveries = counts()
            while not all(all(pair) for pair in deliveries) and time.monotonic() < until:
                time.sleep(0.05)
                deliveries = counts()
            # Allow another replay tick before asserting no duplicate.
            if all(all(pair) for pair in deliveries):
                time.sleep(1.2)
                deliveries = counts()
        provider_count, transcript_count = deliveries[0]
        detail = {"point": point, "scenario": scenario, "ack": reply, "duplicate": duplicate, "card": card,
                  "provider_requests": provider_count, "transcript_count": transcript_count,
                  "daemon_pid": daemon_pid, "previous_server_id": old_id, "server_id": successor,
                  "session_id": sid, "reload_id": reload_id}
        if approval:
            receipts = harness.root / "approval-receipts"
            detail["effects"] = receipts.read_text().splitlines() if receipts.exists() else []
        expected_effects = [] if deny else [f"{token}-0"]
        if shared:
            detail.update(peer_session_id=peer, peer_card=peer_card, peer_reply=peer_reply, peer_duplicate=peer_duplicate,
                          peer_delivery=deliveries[1])
            expected_effects.append(f"{token}_peer-0")
        dump(harness.evidence / f"{label}-delivery.json", detail)
        require(reply["type"] == "done" and duplicate.get("reason") == "not_pending"
                and all(pair == (1, 1) for pair in deliveries)
                and (not overlapping or peer_reply["type"] == "done")
                and (not shared or peer_duplicate.get("reason") == "not_pending")
                and (not approval or sorted(detail["effects"]) == sorted(expected_effects)),
                f"Decision delivery failed: {detail}")
        return detail
    finally:
        if trace is not None and trace.is_file():
            shutil.copy2(trace, harness.evidence / f"{label}-exec.jsonl")
        for name in gates:
            marker(name, "release").touch()
            marker(name, "arm").unlink(missing_ok=True)
