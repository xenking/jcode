#!/usr/bin/env python3
"""Acceptance check for client-opened asks: an attached Harness API client (a
review hub, say) puts an ask card into a session directly and gets the answer
back, with no model turn and no message written in the user's name.

Only the model is fake (scripts/fake_openai_server.py), and it must never be
called: every scenario ends by checking its request log is empty. The daemon,
its API bridge, the WebSocket gateway a paired Desktop uses, pairing and the
pending-ask registry are real. Three clients share one idle session: the opener
("review-hub/1" over the API socket), a local Desktop-style client and a paired
remote client. Each scenario prints PASS or FAIL with what decided it:

1. answered: both other clients are shown the card, labelled with the opener;
   the remote one answers; the local card closes; the opener receives
   `client_ask_resolved` with the record; history holds one decision row and no
   user row.
2. idempotent: opening an open key again returns the same ask, unchanged.
3. update: a new revision reaches both clients; an answer to the old revision
   is refused; the new one is accepted.
4. withdraw: the opener withdraws; both cards close with its reason; the opener
   is told `withdrawn`.
5. reconnect: the opener disconnects; the card stays open; a new opener
   connection lists it, receives the resolution when a person answers, and
   lists the stored record afterwards.
6. restart: after the daemon and bridge restart, history and the list still
   hold every answered record.
7. no-model: the fake provider received zero requests.

Usage: accept_client_ask.py <built jcode binary>
"""
import json
import os
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from accept_ask_multi_client import (  # noqa: E402
    TIMEOUT, closed, free_port, hello, is_ask, unix_client, wait_for, ws_client,
)

ROOT_DIR = Path(__file__).resolve().parent
OPENER = {"client": "Review hub", "key": "merge:batch-1"}
BODY = {"express": 'root = Markdown("Batch [1](https://example.test/b/1)\\n\\n- orc/a!1 `0123abcd` approved by alice")'}


def go_no_go(question="Batch 1 is approved. Merge it with merge-chain?"):
    return [{"question": question, "header": "Merge",
             "options": [{"label": "Go"}, {"label": "No-go"}]}]


def answer(label, revision):
    return {"answers": [{"selected": [label]}], "revision": revision}


def resolved(request_id):
    return lambda f: f.get("ev") == "client_ask_resolved" and f.get("request_id") == request_id


def run(binary):
    results = []
    root = Path(tempfile.mkdtemp(prefix="jc-client-ask-"))
    home, run_dir = root / "home", root / "run"
    for directory in (home, run_dir, root / "os-home", root / "tmp"):
        directory.mkdir(mode=0o700)
    gateway_port = free_port()
    (home / "config.toml").write_text(
        "[gateway]\nenabled = true\nharness_enabled = true\n"
        f"bind_addr = \"127.0.0.1\"\nport = {gateway_port}\n")
    port_file, provider_log = root / "fake.port", root / "provider.jsonl"
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"), "HOME": str(root / "os-home"),
        "TMPDIR": str(root / "tmp"), "JCODE_HOME": str(home), "JCODE_RUNTIME_DIR": str(run_dir),
        "JCODE_TEST_SESSION": "1", "JCODE_NO_TELEMETRY": "1", "JCODE_NON_INTERACTIVE": "1",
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

    def check(name, step):
        try:
            results.append((name, "PASS", step()))
        except Exception as error:  # noqa: BLE001 - report every scenario
            results.append((name, "FAIL", f"{type(error).__name__}: {error}"))

    try:
        fake = spawn([sys.executable, str(ROOT_DIR / "fake_openai_server.py"), "0"], "fake.log",
                     {"FAKE_PORT_FILE": str(port_file), "FAKE_LOG": str(provider_log)})
        wait_for(lambda: port_file.exists() and port_file.read_text().strip(), "fake provider", fake)
        env["JCODE_OPENAI_COMPAT_API_BASE"] = f"http://127.0.0.1:{port_file.read_text().strip()}/v1"
        os.chdir(root)
        base = [str(binary), "--no-update", "--no-selfdev", "--socket", "run/d.sock"]
        api_socket = Path("home/a.sock")

        def start_daemon(suffix=""):
            daemon = spawn([*base, "serve"], f"daemon{suffix}.log")
            wait_for(lambda: (run_dir / "d.sock").is_socket(), "daemon socket", daemon)
            bridge = spawn([*base, "api-bridge", "--api-socket", str(api_socket)], f"bridge{suffix}.log")
            wait_for(api_socket.is_socket, "bridge socket", bridge)
            return daemon, bridge

        daemon, bridge = start_daemon()

        def gateway_up():
            import socket
            try:
                with socket.create_connection(("127.0.0.1", gateway_port), timeout=0.2):
                    return True
            except OSError:
                return False

        def paired(device):
            invite = subprocess.run([*base, "pair", "--harness"], env=env, cwd=root,
                                    capture_output=True, text=True, timeout=TIMEOUT)
            words = (word.strip("`\"',.") for word in (invite.stdout + invite.stderr).split())
            code = next((w for w in words if len(w) == 32 and all(c in "0123456789abcdef" for c in w)), None)
            if code is None:
                raise RuntimeError(f"no harness pairing code in: {invite.stdout} {invite.stderr}")
            body = json.dumps({"code": code, "device_id": device, "device_name": device,
                               "scope": "harness"}).encode()
            reply = urllib.request.urlopen(urllib.request.Request(
                f"http://127.0.0.1:{gateway_port}/pair", data=body,
                headers={"Content-Type": "application/json"}), timeout=TIMEOUT)
            client = ws_client(device, gateway_port, json.loads(reply.read())["token"])
            hello(client, "jcode-desktop-paired/acceptance")
            return client

        wait_for(gateway_up, "gateway listener", daemon)
        local = unix_client("local", api_socket)
        hello(local, "jcode-desktop-panel/acceptance")
        session = local.request("create_session", "attached", working_dir=str(root))["session"]["session_id"]
        local.request("attach_session", "attached", session_id=session)
        remote = paired("laptop-a")
        remote.request("attach_session", "attached", session_id=session)

        def opener_client(name="opener"):
            client = unix_client(name, api_socket)
            hello(client, "review-hub/1")
            client.request("attach_session", "attached", session_id=session)
            return client

        opener = opener_client()

        def open_ask(client, opened_by=OPENER, questions=None, expect_created=True):
            state = client.request("open_client_ask", "client_ask_state", session_id=session,
                                   opened_by=opened_by, questions=questions or go_no_go(), body=BODY)
            assert state["created"] is expect_created, state
            return state

        def shown(client, request_id, revision=0):
            frame = client.wait(lambda f: is_ask(f) and f["request_id"] == request_id
                                and f.get("revision") == revision, f"card {request_id} r{revision}")
            assert frame.get("opened_by") == OPENER or frame.get("opened_by", {}).get("client") == "Review hub", frame
            assert frame.get("requester_label") == "Review hub", frame
            return frame

        def history_rows():
            # Desktop clients page their history; a plain API client gets it whole.
            reader = unix_client("reader", api_socket)
            hello(reader, "acceptance-reader/1")
            reader.request("attach_session", "attached", session_id=session)
            messages = reader.request("get_history", "history", session_id=session)["messages"]
            decisions = [m for m in messages if (m.get("ask") or {}).get("opened_by")]
            users = [m for m in messages if m.get("role") == "user"]
            page = local.request("get_history_page", "history_page", session_id=session,
                                 before=None, limit=50)
            rows = {}
            for fragment in page["fragments"]:
                rows.setdefault(fragment["index"], []).append((fragment["start"], fragment["text"]))
            paged = [json.loads("".join(text for _, text in sorted(parts)))["message"]
                     for _, parts in sorted(rows.items())]
            paged_decisions = [m for m in paged if (m.get("ask") or {}).get("opened_by")]
            assert len(paged_decisions) == len(decisions), (paged, decisions)
            return decisions, users

        def answered():
            request_id = open_ask(opener)["request_id"]
            on_local, on_remote = shown(local, request_id), shown(remote, request_id)
            assert on_local["body"]["type"] == "markdown", on_local
            remote.request("ask_response", "ok", session_id=session, request_id=request_id,
                           response=answer("Go", 0))
            closure = local.wait(closed(request_id), "local card closes")["closure"]
            assert closure["outcome"] == "answered", closure
            frame = opener.wait(resolved(request_id), "opener resolution")
            resolution = frame["resolution"]
            assert resolution["outcome"] == "answered", resolution
            record = resolution["record"]
            assert record["opened_by"] == OPENER, record
            assert record["response"]["answers"][0]["selected"] == ["Go"], record
            decisions, users = history_rows()
            assert len(decisions) == 1 and not users, (decisions, users)
            assert decisions[0]["role"] == "system", decisions
            return (f"local closure {closure}; opener resolution answered by "
                    f"{record.get('answered_by')!r}; history: 1 decision row, 0 user rows")

        def idempotent():
            opened_by = {**OPENER, "key": "merge:batch-2"}
            first = open_ask(opener, opened_by)
            second = open_ask(opener, opened_by, go_no_go("Changed?"), expect_created=False)
            assert first["request_id"] == second["request_id"], (first, second)
            listed = opener.request("list_client_asks", "client_asks", session_id=session)
            assert [a["request_id"] for a in listed["open"]] == [first["request_id"]], listed
            assert listed["open"][0]["questions"][0]["question"].startswith("Batch 1"), listed
            opener.request("withdraw_client_ask", "ok", session_id=session,
                           request_id=first["request_id"], reason="Cleanup")
            opener.wait(resolved(first["request_id"]), "cleanup resolution")
            for client in (local, remote):
                client.wait(closed(first["request_id"]), "cleanup closes")
            return f"same request_id {first['request_id']}, second open created=false, one open ask listed"

        def update():
            opened_by = {**OPENER, "key": "merge:batch-3"}
            request_id = open_ask(opener, opened_by)["request_id"]
            for client in (local, remote):
                client.wait(lambda f: is_ask(f) and f["request_id"] == request_id, "initial card")
            state = opener.request("update_client_ask", "client_ask_state", session_id=session,
                                   request_id=request_id, questions=go_no_go("Batch 3 changed. Merge?"))
            assert state["revision"] == 1, state
            for client in (local, remote):
                frame = client.wait(lambda f: is_ask(f) and f["request_id"] == request_id
                                    and f.get("revision") == 1, "revised card")
                assert frame["questions"][0]["question"] == "Batch 3 changed. Merge?", frame
            stale = local.request("ask_response", None, session_id=session, request_id=request_id,
                                  response=answer("Go", 0))
            assert stale.get("ev") == "error" and stale.get("code") == "ask_revision_changed", stale
            local.request("ask_response", "ok", session_id=session, request_id=request_id,
                          response=answer("No-go", 1))
            frame = opener.wait(resolved(request_id), "opener resolution")
            assert frame["resolution"]["record"]["response"]["answers"][0]["selected"] == ["No-go"], frame
            remote.wait(closed(request_id), "remote card closes")
            return "revision 1 shown on both; stale revision refused; No-go delivered to opener"

        def withdraw():
            opened_by = {**OPENER, "key": "merge:batch-4"}
            request_id = open_ask(opener, opened_by)["request_id"]
            for client in (local, remote):
                client.wait(lambda f: is_ask(f) and f["request_id"] == request_id, "card")
            reason = "Batch 4 got a new push."
            opener.request("withdraw_client_ask", "ok", session_id=session, request_id=request_id, reason=reason)
            closures = [client.wait(closed(request_id), "card closes")["closure"] for client in (local, remote)]
            assert all(c == {"outcome": "withdrawn", "reason": reason} for c in closures), closures
            frame = opener.wait(resolved(request_id), "opener resolution")
            assert frame["resolution"] == {"outcome": "withdrawn", "reason": reason}, frame
            missing = opener.request("withdraw_client_ask", None, session_id=session,
                                     request_id=request_id, reason="again")
            assert missing.get("ev") == "error", missing
            return f"both cards closed with the reason; opener told {frame['resolution']['outcome']}"

        def reconnect():
            nonlocal opener
            opened_by = {**OPENER, "key": "merge:batch-5"}
            request_id = open_ask(opener, opened_by)["request_id"]
            local.wait(lambda f: is_ask(f) and f["request_id"] == request_id, "card")
            remote.wait(lambda f: is_ask(f) and f["request_id"] == request_id, "card")
            opener = None  # dropping the socket disconnects the opener
            time.sleep(0.5)
            back = opener_client("opener-again")
            listed = back.request("list_client_asks", "client_asks", session_id=session)
            assert request_id in [a["request_id"] for a in listed["open"]], listed
            remote.request("ask_response", "ok", session_id=session, request_id=request_id,
                           response=answer("Go", 0))
            frame = back.wait(resolved(request_id), "resolution on the new connection")
            assert frame["resolution"]["outcome"] == "answered", frame
            after = back.request("list_client_asks", "client_asks", session_id=session)
            assert request_id not in [a["request_id"] for a in after["open"]], after
            keys = [r["opened_by"]["key"] for r in after["resolved"]]
            assert "merge:batch-5" in keys, after
            opener = back
            return f"card survived the opener's disconnect; new connection resolved it; stored keys {keys}"

        def restart():
            nonlocal daemon, bridge, local
            for process in (bridge, daemon):
                os.killpg(process.pid, 15)
                process.wait(timeout=5)
            for path in (api_socket, run_dir / "d.sock"):
                if path.is_socket():
                    path.unlink()
            daemon, bridge = start_daemon("-restarted")
            local = unix_client("local-restarted", api_socket)
            hello(local, "jcode-desktop-panel/acceptance")
            local.request("attach_session", "attached", session_id=session)
            decisions, users = history_rows()
            keys = [d["ask"]["opened_by"]["key"] for d in decisions]
            assert keys == ["merge:batch-1", "merge:batch-3", "merge:batch-5"], keys
            assert not users, users
            listed = local.request("list_client_asks", "client_asks", session_id=session)
            assert [r["opened_by"]["key"] for r in listed["resolved"]] == keys, listed
            assert listed["open"] == [], listed
            return f"after restart: decision rows {keys}, no user rows, list resolved matches"

        def no_model():
            text = provider_log.read_text() if provider_log.exists() else ""
            count = len([line for line in text.splitlines() if line.strip()])
            assert count == 0, f"{count} provider requests"
            return "0 provider requests"

        check("answered", answered)
        check("idempotent", idempotent)
        check("update", update)
        check("withdraw", withdraw)
        check("reconnect", reconnect)
        check("restart", restart)
        check("no-model", no_model)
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
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    sys.exit(run(Path(sys.argv[1]).resolve(strict=True)))
