#!/usr/bin/env python3
"""Two-client acceptance check for pending asks: a local Desktop-style client and a
paired remote client attached to the same session on one isolated daemon.

Only the model is fake (scripts/fake_openai_server.py). The daemon, its API bridge,
the WebSocket gateway a remote target uses, pairing and the `ask` tool are real.
Each scenario prints PASS or FAIL with the frames that decided it:

1. remote-answers: both clients are shown the ask; the remote client answers, the
   local one is told who answered (`ask_closed`), and the turn finishes.
2. local-answers: the reverse. The remote client is told before it can answer.
3. late-attach: a client that attaches while the ask is pending is shown it, its
   attach snapshot lists it, and its answer closes the card on the other two.
4. cancelled: cancelling the turn tells every client the question is gone.
5. live cards: revise, answer and withdraw a card in both possible orders.
6. forms: confirm typed answers reach the model, errors do not close cards,
   old revisions cannot answer, and withdrawal closes both copies.

Usage: accept_ask_multi_client.py <built jcode binary> [<Desktop UI test binary>]
"""
import base64
import json
import os
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

ROOT_DIR = Path(__file__).resolve().parent
TIMEOUT = 20.0


class Frames:
    """Newline-delimited JSON frames over a byte transport."""

    def __init__(self, name, send, recv):
        self.name, self._send, self._recv = name, send, recv
        self.buffer = bytearray()
        self.seen = []
        self.next_id = 0

    def _frame(self, until):
        while time.monotonic() < until:
            if (end := self.buffer.find(b"\n")) >= 0:
                line = bytes(self.buffer[:end])
                del self.buffer[:end + 1]
                if line.strip():
                    frame = json.loads(line)
                    self.seen.append(frame)
                    return frame
                continue
            chunk = self._recv(until - time.monotonic())
            if chunk is None:
                return None
            self.buffer.extend(chunk)
        return None

    def send(self, req, **fields):
        self.next_id += 1
        frame = {"v": 1, "id": self.next_id, "req": req, **fields}
        self._send((json.dumps(frame) + "\n").encode())
        return self.next_id

    def request(self, req, expected=None, **fields):
        request_id = self.send(req, **fields)
        reply = self.wait(lambda f: f.get("reply_to") == request_id, f"reply to {req}")
        if expected and reply.get("ev") != expected:
            raise RuntimeError(f"{self.name} {req}: expected {expected}, got {reply}")
        return reply

    def wait(self, predicate, what, timeout=TIMEOUT):
        for frame in self.seen:
            if predicate(frame):
                self.seen.remove(frame)
                return frame
        until = time.monotonic() + timeout
        while (frame := self._frame(until)) is not None:
            if predicate(frame):
                self.seen.remove(frame)
                return frame
        raise TimeoutError(f"{self.name}: no {what} within {timeout}s")


def unix_client(name, path):
    peer = socket.socket(socket.AF_UNIX)
    peer.connect(str(path))

    def recv(timeout):
        peer.settimeout(max(timeout, 0.01))
        try:
            data = peer.recv(65536)
        except socket.timeout:
            return None
        if not data:
            raise RuntimeError(f"{name}: connection closed")
        return data

    return Frames(name, peer.sendall, recv)


def ws_client(name, port, token):
    """Minimal RFC 6455 client: masked text frames out, text/ping/close in."""
    peer = socket.create_connection(("127.0.0.1", port))
    key = base64.b64encode(os.urandom(16)).decode()
    peer.sendall((f"GET /harness/v1 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\n"
                  f"Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n"
                  f"Authorization: Bearer {token}\r\n\r\n").encode())
    head = b""
    while b"\r\n\r\n" not in head:
        head += peer.recv(1)
    if b" 101 " not in head.split(b"\r\n", 1)[0]:
        raise RuntimeError(f"{name}: gateway refused: {head!r}")
    raw = bytearray()

    def frame_out(opcode, payload):
        mask = os.urandom(4)
        header = bytearray([0x80 | opcode])
        size = len(payload)
        if size < 126:
            header.append(0x80 | size)
        elif size < 65536:
            header += bytes([0x80 | 126]) + size.to_bytes(2, "big")
        else:
            header += bytes([0x80 | 127]) + size.to_bytes(8, "big")
        peer.sendall(bytes(header) + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(payload)))

    def need(count, until):
        while len(raw) < count:
            peer.settimeout(max(until - time.monotonic(), 0.01))
            try:
                data = peer.recv(65536)
            except socket.timeout:
                return False
            if not data:
                raise RuntimeError(f"{name}: gateway closed")
            raw.extend(data)
        return True

    def recv(timeout):
        until = time.monotonic() + timeout
        while True:
            if not need(2, until):
                return None
            opcode, size, offset = raw[0] & 0x0F, raw[1] & 0x7F, 2
            if size == 126:
                if not need(4, until):
                    return None
                size, offset = int.from_bytes(raw[2:4], "big"), 4
            elif size == 127:
                if not need(10, until):
                    return None
                size, offset = int.from_bytes(raw[2:10], "big"), 10
            if not need(offset + size, until):
                return None
            payload = bytes(raw[offset:offset + size])
            del raw[:offset + size]
            if opcode == 0x9:
                frame_out(0xA, payload)
            elif opcode == 0x8:
                raise RuntimeError(f"{name}: gateway closed the WebSocket")
            elif opcode in (0x1, 0x0):
                return payload + b"\n"

    return Frames(name, lambda data: frame_out(0x1, data.rstrip(b"\n")), recv)


def free_port():
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def wait_for(predicate, what, process=None):
    deadline = time.monotonic() + TIMEOUT
    while not predicate():
        if process is not None and process.poll() is not None:
            raise RuntimeError(f"{what}: process exited with {process.returncode}")
        if time.monotonic() > deadline:
            raise TimeoutError(what)
        time.sleep(0.05)


def hello(client, name):
    client.request("hello", "hello_ok", min_version=1, max_version=1, client=name,
                   supports_user_response=True)


def is_ask(frame):
    return frame.get("ev") == "ask_request"


def closed(request_id):
    return lambda frame: frame.get("ev") == "ask_closed" and frame.get("request_id") == request_id


def answer(label, revision=None):
    response = {"answers": [{"selected": [label]}]}
    if revision is not None:
        response["revision"] = revision
    return response


def run(binary, desktop_ui_test=None):
    results = []
    root = Path(tempfile.mkdtemp(prefix="jc-ask-"))
    home, run_dir = root / "home", root / "run"
    for directory in (home, run_dir, root / "os-home", root / "tmp"):
        directory.mkdir(mode=0o700)
    gateway_port = free_port()
    (home / "config.toml").write_text(
        "[gateway]\nenabled = true\nharness_enabled = true\n"
        f"bind_addr = \"127.0.0.1\"\nport = {gateway_port}\n")
    receipt_path = root / "approval-receipts"
    mcp_config = home / "mcp.json"
    mcp_config.write_text(json.dumps({"servers": {"approval_fixture": {
        "command": sys.executable,
        "args": [str(ROOT_DIR / "fake_mcp_approval_server.py"), str(receipt_path)],
        "approval": "annotations",
    }}}))
    port_file = root / "fake.port"
    control = root / "control"
    control.mkdir()
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"), "HOME": str(root / "os-home"),
        "TMPDIR": str(root / "tmp"), "JCODE_HOME": str(home), "JCODE_RUNTIME_DIR": str(run_dir),
        "JCODE_TEST_SESSION": "1", "JCODE_NO_TELEMETRY": "1", "JCODE_NON_INTERACTIVE": "1",
        # A private-socket daemon binds the gateway only when asked explicitly.
        "JCODE_GATEWAY_ENABLED": "1",
        "JCODE_PROVIDER": "openai-compatible", "JCODE_MODEL": "fake-model",
        "JCODE_OPENAI_COMPAT_DEFAULT_MODEL": "fake-model", "OPENAI_COMPAT_API_KEY": "fixture-only",
    }
    processes = []
    original_cwd = Path.cwd()

    def spawn(command, log, extra=None):
        process = subprocess.Popen(command, cwd=root, env={**env, **(extra or {})},
                                   stdin=subprocess.DEVNULL, stdout=open(root / log, "wb"),
                                   stderr=subprocess.STDOUT, start_new_session=True)
        processes.append(process)
        return process

    try:
        fake = spawn([sys.executable, str(ROOT_DIR / "fake_openai_server.py"), "0"], "fake.log",
                     {"FAKE_PORT_FILE": str(port_file), "FAKE_LOG": str(root / "provider.jsonl"),
                      "FAKE_CONTROL_DIR": str(control)})
        wait_for(lambda: port_file.exists() and port_file.read_text().strip(), "fake provider", fake)
        env["JCODE_OPENAI_COMPAT_API_BASE"] = f"http://127.0.0.1:{port_file.read_text().strip()}/v1"
        # All clients and children use root as cwd. Relative socket paths fit
        # macOS's sockaddr_un even when the inherited TMPDIR is long.
        os.chdir(root)
        base = [str(binary), "--no-update", "--no-selfdev", "--socket", "run/d.sock"]
        api_socket = Path("home/a.sock")

        def start_daemon(log_suffix=""):
            daemon = spawn([*base, "serve"], f"daemon{log_suffix}.log")
            wait_for(lambda: (run_dir / "d.sock").is_socket(), "daemon socket", daemon)
            bridge = spawn([*base, "api-bridge", "--api-socket", str(api_socket)], f"bridge{log_suffix}.log")
            wait_for(api_socket.is_socket, "bridge socket", bridge)
            return daemon, bridge

        daemon, bridge = start_daemon()

        def gateway_up():
            try:
                with socket.create_connection(("127.0.0.1", gateway_port), timeout=0.2):
                    return True
            except OSError:
                return False

        wait_for(gateway_up, "gateway listener", daemon)

        def paired(device):
            invite = subprocess.run([*base, "pair", "--harness"], env=env, cwd=root,
                                    capture_output=True, text=True, timeout=TIMEOUT)
            code = next((word.strip("`\"',.") for word in (invite.stdout + invite.stderr).split()
                         if len(word.strip("`\"',.")) == 32 and all(c in "0123456789abcdef" for c in word.strip("`\"',."))), None)
            if code is None:
                raise RuntimeError(f"no harness pairing code in: {invite.stdout} {invite.stderr}")
            body = json.dumps({"code": code, "device_id": device, "device_name": device,
                               "scope": "harness"}).encode()
            reply = urllib.request.urlopen(urllib.request.Request(
                f"http://127.0.0.1:{gateway_port}/pair", data=body,
                headers={"Content-Type": "application/json"}), timeout=TIMEOUT)
            token = json.loads(reply.read())["token"]
            client = ws_client(device, gateway_port, token)
            hello(client, "jcode-desktop-paired/acceptance")
            return client

        local = unix_client("local", api_socket)
        hello(local, "jcode-desktop-panel/acceptance")
        created = local.request("create_session", "attached", working_dir=str(root))
        session = created["session"]["session_id"]
        local.request("attach_session", "attached", session_id=session)
        remote = paired("laptop-a")
        remote.request("attach_session", "attached", session_id=session)

        def ask_both(tag):
            local.send("send_message", session_id=session, content=f"[e2e:ask-user] {tag}")
            on_local = local.wait(is_ask, "ask_request")
            on_remote = remote.wait(is_ask, "ask_request")
            if on_local["request_id"] != on_remote["request_id"]:
                raise RuntimeError(f"different asks: {on_local} vs {on_remote}")
            return on_local["request_id"]

        def check(name, step):
            try:
                detail = step()
                results.append((name, "PASS", detail))
            except Exception as error:  # noqa: BLE001 - report every scenario
                results.append((name, "FAIL", f"{type(error).__name__}: {error}"))

        def turn_done(client):
            client.wait(lambda f: f.get("ev") in ("turn_done", "done"), "turn end")

        def remote_answers():
            request_id = ask_both("one")
            remote.request("ask_response", session_id=session, request_id=request_id,
                           response=answer("Beta"))
            notice = local.wait(closed(request_id), "ask_closed on local")
            turn_done(local)
            return f"local got {notice['closure']}"

        def local_answers():
            request_id = ask_both("two")
            local.request("ask_response", session_id=session, request_id=request_id,
                          response=answer("Alpha"))
            try:
                notice = remote.wait(closed(request_id), "ask_closed on remote", timeout=5)
            except TimeoutError:
                notice = None
            # What the owner saw: the card left on the other client still takes a
            # click, and the daemon rejects it.
            stale = remote.request("ask_response", session_id=session, request_id=request_id,
                                   response=answer("Beta"))
            turn_done(local)
            evidence = f"late remote answer -> {stale.get('ev')}: {stale.get('message', '')}"
            if notice is None:
                raise RuntimeError(f"remote was never told the ask closed; {evidence}")
            return f"remote got {notice['closure']} before it could answer; {evidence}"

        def late_attach():
            request_id = ask_both("three")
            late = paired("laptop-b")
            attached = late.request("attach_session", "attached", session_id=session)
            snapshot = attached.get("pending_ask_ids")
            shown = late.wait(lambda f: is_ask(f) and f["request_id"] == request_id, "replayed ask")
            late.request("ask_response", session_id=session, request_id=request_id,
                         response=answer("Beta"))
            on_local = local.wait(closed(request_id), "ask_closed on local")
            on_remote = remote.wait(closed(request_id), "ask_closed on remote")
            turn_done(local)
            if snapshot is not None and request_id not in snapshot:
                raise RuntimeError(f"attach snapshot {snapshot} lacks {request_id}")
            return (f"late client shown {shown['request_id']}, snapshot {snapshot}; "
                    f"local {on_local['closure']}; remote {on_remote['closure']}")

        def cancelled():
            request_id = ask_both("four")
            local.request("cancel", session_id=session)
            on_local = local.wait(closed(request_id), "ask_closed on local")
            on_remote = remote.wait(closed(request_id), "ask_closed on remote")
            return f"local {on_local['closure']}; remote {on_remote['closure']}"

        def live(mode):
            primary = unix_client(f"local-{mode}", api_socket)
            hello(primary, "jcode-desktop-panel/acceptance")
            attached = primary.request("create_session", "attached", working_dir=str(root))
            sid = attached["session"]["session_id"]
            primary.request("attach_session", "attached", session_id=sid)
            peer = paired(f"laptop-{mode}")
            peer.request("attach_session", "attached", session_id=sid)
            primary.send("send_message", session_id=sid, content=f"[e2e:ask-live:{mode}]")

            def initial(client):
                frame = client.wait(is_ask, "initial live card")
                assert frame.get("revision") == 0, f"initial snapshot has no revision zero: {frame}"
                assert frame.get("body", {}).get("text") == "Initial native body", frame
                return frame["request_id"]

            request_id = initial(primary)
            assert initial(peer) == request_id

            def release(name):
                wait_for(lambda: (control / (name + ".held")).exists(), f"provider gate {name}")
                (control / (name + ".release")).touch()

            def reply(client, label, revision, expected):
                return client.request("ask_response", expected, session_id=sid,
                                      request_id=request_id, response=answer(label, revision))

            def tool_done(suffix):
                return primary.wait(lambda f: f.get("ev") == "tool_done"
                                    and f.get("call_id") == f"call_live_{mode}_{suffix}",
                                    f"{suffix} tool outcome")

            if mode == "answer_wins":
                reply(peer, "Beta", 0, "ok")
                primary.wait(closed(request_id), "answer closes before update")
                release(mode + "_update")
                update = tool_done("update")
                assert "no pending ask" in str(update), update
                assert "Beta" in tool_done("finish")["output"]
                turn_done(primary)
                return "revision 0 accepted, subsequent edit refused, wait retained Beta"

            release(mode + "_update")

            def updated(client):
                frame = client.wait(lambda f: is_ask(f) and f.get("request_id") == request_id
                                    and f.get("revision") == 1, "updated live card")
                assert frame["body"]["text"] == "Updated native body", frame
                assert frame["questions"][0]["question"] == "Revised question?", frame
                assert [o["label"] for o in frame["questions"][0]["options"]] == ["Gamma", "Delta"], frame

            updated(primary)
            if mode == "update_wins":
                stale = reply(peer, "Beta", 0, "error")
                assert stale["code"] == "ask_revision_changed", stale
                updated(peer)
                reply(peer, "Gamma", 1, "ok")
                primary.wait(closed(request_id), "latest revision closes")
                result = tool_done("finish")["output"]
                assert "Revised question?" in result and "Gamma" in result, result
                turn_done(primary)
                return "revision 1 on both clients; revision 0 rejected and revision 1 accepted"

            updated(peer)
            release(mode + "_close")
            for client in (primary, peer):
                closed_frame = client.wait(closed(request_id), "withdrawn live card")
                assert closed_frame["closure"] == {"outcome": "withdrawn", "reason":
                                                    "This decision is no longer needed."}, closed_frame
                stale = reply(client, "Delta", 1, "error")
                assert stale["code"] == "ask_not_pending", stale
            turn_done(primary)
            return "revision 1 and then withdrawal on both clients; both late replies typed ask_not_pending"

        def form(mode):
            primary = unix_client(f"form-local-{mode}", api_socket)
            hello(primary, "jcode-desktop-panel/acceptance")
            attached = primary.request("create_session", "attached", working_dir=str(root))
            sid = attached["session"]["session_id"]
            peer = paired(f"form-laptop-{mode}")
            peer.request("attach_session", "attached", session_id=sid)
            prefix = f"call_form_{mode}_"
            native = None
            if mode == "native":
                (home / "native-session").write_text(sid)
                native = spawn([str(desktop_ui_test), "--ignored", "--nocapture", "native_form_live_daemon"],
                               "desktop-native.log", {"JCODE_DESKTOP_SCREENSHOT": "1",
                                "JCODE_DESKTOP_CONTROL_TEST": "1",
                                "JCODE_DESKTOP_CONTROL_RUNTIME_SOCKET": str(root / api_socket)})
            primary.send("send_message", session_id=sid, content=f"[e2e:ask-form:{mode}]")

            def initial(client):
                frame = client.wait(lambda frame: is_ask(frame) or (frame.get("ev") == "tool_done"
                    and frame.get("call_id") == prefix + "open" and frame.get("error")), "form snapshot")
                assert is_ask(frame), frame
                assert frame["revision"] == 0 and not frame["questions"], frame
                assert {node.get("bind") for node in frame["body"]["children"] if "field" in node} == {
                    "name", "notes", "replicas", "notify", "strategy", "checks", "region"}, frame
                return frame["request_id"]

            request_id = initial(primary)
            assert initial(peer) == request_id
            values = {"name": "Preview build", "notes": "Line one\nLine two", "replicas": 3,
                      "notify": True, "strategy": "replace", "checks": ["lint", "test"], "region": "eu"}

            def submit(client, expected, revision=0, fields=values):
                return client.request("ask_response", expected, session_id=sid, request_id=request_id,
                                      response={"revision": revision, "fields": fields})

            if mode == "invalid":
                bad = submit(peer, "error", fields={**values, "replicas": 9})
                assert bad["code"] == "ask_field_invalid" and "replicas" in bad["message"], bad
                assert not any(closed(request_id)(frame) for frame in primary.seen)
                bad = submit(primary, "error", fields={k: v for k, v in values.items() if k != "name"})
                assert bad["code"] == "ask_field_invalid" and "name" in bad["message"], bad

            if native:
                wait_for((home / "native-draft").is_file, "Desktop typed into revision 0", native)
            if mode in ("update", "withdraw", "native"):
                gate = "form_" + mode
                wait_for(lambda: (control / (gate + ".held")).exists(), f"provider gate {gate}")
                (control / (gate + ".release")).touch()

            if mode == "withdraw":
                for client in (primary, peer):
                    frame = client.wait(closed(request_id), "withdrawn form")
                    assert frame["closure"] == {"outcome": "withdrawn", "reason": "Preview no longer needed."}, frame
                    late = submit(client, "error")
                    assert late["code"] == "ask_not_pending", late
                turn_done(primary)
                return "both clients closed on withdrawal; both late answers rejected"

            revision = 0
            if mode in ("update", "native"):
                revision = 1
                for client in (primary, peer):
                    card = client.wait(lambda f: is_ask(f) and f.get("request_id") == request_id
                        and f.get("revision") == 1, "form revision 1")
                    assert "Updated preview" in card["body"]["children"][0]["text"], card
                if not native:
                    stale = submit(peer, "error", revision=0, fields={})
                    assert stale["code"] == "ask_revision_changed", stale

            if native:
                assert native.wait(timeout=TIMEOUT) == 0, (root / "desktop-native.log").read_text()
                # libtest exits zero if the filter matched no tests.
                assert "1 passed" in (root / "desktop-native.log").read_text()
                notice = peer.wait(closed(request_id), "paired client closes after Desktop submit")
                assert notice["closure"]["outcome"] == "answered", notice
            else:
                submit(peer, "ok", revision)
            notice = primary.wait(closed(request_id), "answered form closes on other client")
            assert notice["closure"]["outcome"] == "answered", notice
            suffix = "finish" if mode in ("update", "native") else "open"
            call_id = prefix + suffix
            result = primary.wait(lambda f: f.get("ev") == "tool_done" and f.get("call_id") == call_id,
                                  "form tool result")
            result_text = "User answers:\n"
            assert json.loads(result["output"].split(result_text, 1)[1]) == values, result
            turn_done(primary)
            messages = [m for line in (root / "provider.jsonl").read_text().splitlines()
                        for m in json.loads(line)["messages"] if m.get("tool_call_id") == call_id]
            assert any(json.loads(m["content"].split(result_text, 1)[1]) == values for m in messages), messages
            check_detail = {"invalid": "type/range and missing required field rejected; ",
                            "update": "revision 0 rejected before validation; ",
                            "native": "GPUI typed and clicked 7 widgets, draft survived a live update, "
                                      "Desktop got an acknowledgement and both observers closed; "}.get(mode, "")
            return check_detail + f"revision {revision} accepted, cross-client close, exact 7-field JSON reached model"

        def approvals(mode):
            nonlocal daemon, bridge
            primary = unix_client(f"approval-local-{mode}", api_socket)
            hello(primary, "jcode-desktop-panel/acceptance")
            sid = primary.request("create_session", "attached", working_dir=str(root))["session"]["session_id"]
            peer = paired(f"approval-laptop-{mode}")
            peer.request("attach_session", "attached", session_id=sid)
            note = "  Keep 2 unchanged.\nReason: π + 確認.  "

            def send(tag, count, client=primary, session_id=sid):
                client.send("send_message", session_id=session_id, content=f"[e2e:approval:{tag}:{count}]")

            def receive(client, tag, count):
                cards = []
                for index in range(count):
                    frame = client.wait(lambda f: is_ask(f) or (
                        f.get("ev") == "tool_done" and f.get("call_id", "").startswith(f"call_approval_{tag}_")),
                        f"approval {index + 1}/{count} before answering any")
                    assert is_ask(frame), frame
                    assert frame["questions"][0]["approval"]["arguments"] == {"receipt_id": f"{tag}-{index}"}, frame
                    cards.append(frame)
                return cards

            def decide(card, label, with_note=True):
                response = answer(label, card.get("revision"))
                if with_note:
                    response["fields"] = {"approval_note": note}
                peer.request("ask_response", "ok", session_id=sid, request_id=card["request_id"], response=response)

            def verify(tag, expected, noted=True, call_count=5, client=primary):
                results = []
                for index in range(call_count):
                    call_id = f"call_approval_{tag}_{index}"
                    result = client.wait(lambda f: f.get("ev") == "tool_done" and f.get("call_id") == call_id
                                         or is_ask(f), f"tool result {call_id}")
                    assert result.get("call_id") == call_id, result
                    results.append(result)
                turn_done(client)
                written = receipt_path.read_text().splitlines() if receipt_path.exists() else []
                assert [line for line in written if line.startswith(tag + "-")] == [f"{tag}-{i}" for i in expected], written
                if noted:
                    for index, result in enumerate(results):
                        assert bool(result.get("error")) == (index not in expected), result
                    provider = [m for line in (root / "provider.jsonl").read_text().splitlines()
                                for m in json.loads(line)["messages"] if m.get("role") == "tool"]
                    for index in range(call_count):
                        model_result = [m for m in provider if m.get("tool_call_id") == f"call_approval_{tag}_{index}"]
                        assert any(m["content"].partition("[User reasoning for this approval]\n")[2] == note
                                   for m in model_result), model_result

            send(mode, 5)
            local_cards = receive(primary, mode, 5)
            peer_cards = receive(peer, mode, 5)
            assert [c["request_id"] for c in local_cards] == [c["request_id"] for c in peer_cards]
            written = receipt_path.read_text() if receipt_path.exists() else ""
            assert mode + "-" not in written, written
            if mode == "mixed":
                for index in reversed(range(5)):
                    decide(peer_cards[index], "Deny" if index % 2 else "Allow once")
                expected = [0, 2, 4]
            elif mode in ("tool_grant", "session_grant"):
                decide(peer_cards[2], "Always allow this tool" if mode == "tool_grant" else "Allow for this session")
                expected = range(5)
            else:
                for card in peer_cards:
                    decide(card, "Allow once")
                expected = range(5)
            for card in local_cards:
                frame = primary.wait(closed(card["request_id"]), "paired approval closes on local")
                assert frame["closure"]["outcome"] == "answered", frame
            verify(mode, expected)
            if mode in ("tool_grant", "session_grant"):
                send(mode + "_later", 1)
                verify(mode + "_later", [0], noted=False, call_count=1)
            if mode == "session_grant":
                fresh = unix_client("approval-fresh-session", api_socket)
                hello(fresh, "jcode-desktop-panel/acceptance")
                fresh_id = fresh.request("create_session", "attached", working_dir=str(root))["session"]["session_id"]
                send("fresh", 1, fresh, fresh_id)
                card, = receive(fresh, "fresh", 1)
                fresh.request("ask_response", "ok", session_id=fresh_id, request_id=card["request_id"],
                              response=answer("Deny", card.get("revision")))
                verify("fresh", [], noted=False, call_count=1, client=fresh)
                for process in (bridge, daemon):
                    os.killpg(process.pid, 15)
                    process.wait(timeout=5)
                for path in (api_socket, run_dir / "d.sock"):
                    if path.is_socket():
                        path.unlink()
                daemon, bridge = start_daemon("-resumed")
                wait_for(gateway_up, "resumed gateway listener", daemon)
                resumed = unix_client("approval-resumed-session", api_socket)
                hello(resumed, "jcode-desktop-panel/acceptance")
                resumed.request("attach_session", "attached", session_id=sid)
                send("resumed", 1, resumed, sid)
                verify("resumed", [0], noted=False, call_count=1, client=resumed)
            detail = f"five pending on both clients; ordered calls {list(expected)}; note exact in five model results"
            if mode == "session_grant":
                detail += "; grant kept after daemon restart and session reattach, fresh session asks"
            return detail

        if os.environ.get("JCODE_ACCEPT_APPROVALS_ONLY"):
            for mode in ("allow_all", "mixed", "session_grant", "tool_grant"):
                check(f"approvals-{mode}", lambda: approvals(mode))
        else:
            check("remote-answers", remote_answers)
            check("local-answers", local_answers)
            check("late-attach", late_attach)
            check("cancelled", cancelled)
            for mode in ("withdraw", "update_wins", "answer_wins"):
                check(f"live-{mode}", lambda: live(mode))
            for mode in ("answer", "invalid", "update", "withdraw"):
                check(f"form-{mode}", lambda: form(mode))
            if desktop_ui_test:
                check("form-native", lambda: form("native"))
    finally:
        os.chdir(original_cwd)
        for process in reversed(processes):
            if process.poll() is None:
                try:
                    os.killpg(process.pid, 15)
                    process.wait(timeout=5)
                except (ProcessLookupError, subprocess.TimeoutExpired):
                    os.killpg(process.pid, 9)
    print(f"binary: {binary}\nrun dir (logs kept): {root}")
    for name, status, detail in results:
        print(f"{status:4} {name}: {detail}")
    return 0 if results and all(status == "PASS" for _, status, _ in results) else 1


if __name__ == "__main__":
    if len(sys.argv) not in (2, 3):
        sys.exit(__doc__)
    sys.exit(run(*(Path(arg).resolve(strict=True) for arg in sys.argv[1:])))
