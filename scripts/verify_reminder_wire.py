#!/usr/bin/env python3
"""Drive a coordinator on an isolated daemon and assert captured HTTP requests."""

import argparse
from collections import Counter
from http.server import ThreadingHTTPServer
from itertools import count
import json
import os
from pathlib import Path
import re
import runpy
import subprocess
import tempfile
import threading
import time

from audit_reminders import compile_estimator, estimate, reminder_kind


fixture = runpy.run_path(str(Path(__file__).with_name("accept-ask-reload.py")))
Client, BaseProvider = fixture["Client"], fixture["Provider"]
TURN = re.compile(r"REMINDER_WIRE_TURN_(\d+)")
WORKER = re.compile(r"REMINDER_WIRE_WORKER_(\d+)")
SKILLS = ("wire-alpha", "wire-beta", "wire-gamma")
PLAN_HEADERS = ("## Current todo plan", "## Plan status at the compaction checkpoint")
TIMESTAMP = re.compile(r"^\[\d{4}-\d{2}-\d{2}T[^\]]+\] ")


class Provider(BaseProvider):
    def do_POST(self):
        payload = json.loads(self.rfile.read(int(self.headers["content-length"])))
        messages = payload.get("messages", [])
        self.server.requests.append(messages)
        user = [m.get("content") or "" for m in messages if m.get("role") == "user"]
        context = "\n".join(value if isinstance(value, str) else json.dumps(value) for value in user)
        worker = WORKER.search(context)
        turns = TURN.findall(context)
        turn = int(turns[-1]) if turns else 0
        call_id = f"call_reminder_wire_{turn}"
        delta, finish = {"role": "assistant", "content": "WIRE_ACK"}, "stop"
        if worker:
            self.server.release_workers.wait(timeout=30)
            delta["content"] = f"WORKER_RESULT_{worker[1]} " + "Fixture verification succeeded. " * 24
        elif 1 <= turn <= 30 and not any(m.get("tool_call_id") == call_id for m in messages):
            name = f"wire-task-{turn:02d}"
            args = {"intent": "Record one isolated coordinator update", "add": [
                {"name": name, "status": "completed", "priority": "medium", "confidence": "verified"},
            ]}
            delta = {"role": "assistant", "tool_calls": [{"index": 0, "id": call_id, "type": "function",
                     "function": {"name": "todo", "arguments": json.dumps(args)}}]}
            finish = "tool_calls"
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.end_headers()
        for choices in [[{"index": 0, "delta": delta}], [{"index": 0, "delta": {}, "finish_reason": finish}]]:
            chunk = {"id": "fake", "object": "chat.completion.chunk", "model": "fake-model", "choices": choices}
            self.wfile.write(b"data: " + json.dumps(chunk).encode() + b"\n\n")
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()


def checkpoint(home, session_id):
    # The fixture has no earlier model decisions. Seed a textual checkpoint so
    # the run exercises post-compaction replay without asking a model to compact.
    path = home / "sessions" / f"{session_id}.json"
    data = json.loads(path.read_bytes())
    journal = path.with_suffix(".journal.jsonl")
    if journal.is_file():
        seen = {message["id"] for message in data["messages"]}
        for line in journal.read_bytes().splitlines():
            row = json.loads(line)
            for message in row.get("append_messages", []):
                if message["id"] not in seen:
                    seen.add(message["id"])
                    data["messages"].append(message)
            data.setdefault("replay_events", []).extend(row.get("append_replay_events", []))
    n = len(data["messages"])
    data["compaction"] = {"summary_text": "Isolated reminder acceptance checkpoint.", "plan_context": "",
                          "covers_up_to_turn": n, "original_turn_count": n, "compacted_count": n}
    path.write_text(json.dumps(data))
    if journal.exists():
        journal.write_text("")


DIGEST_MEMBER = "reminder-wire-await-member"
DIGEST_TASK = "reminder-wire-task"
DIGEST_TAIL = "REMINDER_WIRE_STALE_BACKGROUND_TAIL"


def seed_reminder_digest(home, session_id):
    directory = home / "deferred-wakes" / "reminders"
    directory.mkdir(parents=True, exist_ok=True)
    snapshots = {
        "await-wire": {"Await": [{"id": DIGEST_MEMBER, "name": DIGEST_MEMBER,
                                 "status": "running", "activity_ms": 0, "stalled": False}]},
        f"bg-elapsed:{DIGEST_TASK}": {"Background": {"kind": "background_elapsed",
                                                    "summary": "Wire build · 900s",
                                                    "text": f"Wire build\n\n```\n{DIGEST_TAIL}\n```"}},
    }
    (directory / f"{session_id}.json").write_text(json.dumps({
        "deadline_ms": 0, "delivered": {}, "last_await_ms": None,
        "items": {name: {"first_seen_ms": 0, "snapshot": snapshot}
                  for name, snapshot in snapshots.items()},
    }))


def run(binary, output, expect_old, saved):
    provider = ThreadingHTTPServer(("127.0.0.1", 0), Provider)
    provider.requests = []
    provider.release_workers = threading.Event()
    server = threading.Thread(target=provider.serve_forever, daemon=True)
    server.start()
    ids = count(1)
    roots = Path(os.environ.get("JCODE_SCRATCH_DIR", tempfile.gettempdir()))
    with tempfile.TemporaryDirectory(prefix="jcode-rem-wire-", dir=roots) as temp:
        work = Path(temp).resolve()
        home, runtime, jhome = (work / name for name in ("home", "run", "jcode"))
        for path in (home, runtime, jhome):
            path.mkdir(mode=0o700)
        for skill in SKILLS:
            directory = work / ".jcode" / "skills" / skill
            directory.mkdir(parents=True)
            (directory / "SKILL.md").write_text(
                f"---\nname: {skill}\ndescription: Fixture mode\n---\nBODY_{skill}\n"
            )
        sock = str(runtime / "j.sock")
        env = {"PATH": os.environ["PATH"], "HOME": str(home), "USER": "test", "TERM": "xterm-256color",
               "TMPDIR": str(runtime), "XDG_RUNTIME_DIR": str(runtime), "JCODE_HOME": str(jhome),
               "JCODE_RUNTIME_DIR": str(runtime), "JCODE_SOCKET": sock, "JCODE_TEST_SESSION": "1",
               "JCODE_OPENAI_COMPAT_API_BASE": f"http://127.0.0.1:{provider.server_port}/v1",
               "OPENAI_COMPAT_API_KEY": "fixture-only", "JCODE_OPENAI_COMPAT_DEFAULT_MODEL": "fake-model",
               "JCODE_NO_TELEMETRY": "1", "JCODE_TELEMETRY": "off", "JCODE_NO_AUTO_UPDATE": "1",
               "JCODE_MEMORY_ENABLED": "false", "JCODE_MEMORY_SIDECAR_ENABLED": "false"}
        argv = [str(binary.resolve()), "--no-update", "--no-selfdev", "--provider", "openai-compatible",
                "--model", "fake-model"]

        daemon = None
        log = (output / "daemon.log").open("wb")

        def start():
            nonlocal daemon
            daemon = subprocess.Popen(argv + ["--socket", sock, "serve"], env=env, cwd=work,
                                      stdout=log, stderr=log)
            deadline = time.monotonic() + 25
            while not Path(sock).exists():
                if daemon.poll() is not None or time.monotonic() >= deadline:
                    raise AssertionError("isolated daemon did not create its socket")
                time.sleep(.05)

        def stop():
            nonlocal daemon
            if daemon is not None:
                daemon.terminate()
                try:
                    daemon.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    daemon.kill()
                    daemon.wait(timeout=5)
                daemon = None
                Path(sock).unlink(missing_ok=True)

        def command(client, kind, reply="done", **kwargs):
            deadline = time.monotonic() + 20
            while True:
                id = next(ids)
                client.send(type=kind, id=id, **kwargs)
                event = client.until(lambda event: event.get("id") == id and event["type"] in (reply, "error"))
                if event["type"] == reply:
                    return event
                if (kind != "message" or event.get("message") != "Already processing a message"
                        or time.monotonic() >= deadline):
                    raise AssertionError((kind, event))
                time.sleep(.05)

        def attach(target=None):
            client = Client(sock)
            id = next(ids)
            client.send(type="subscribe", id=id, target_session_id=target, working_dir=str(work),
                        continue_on_disconnect=True)
            session = client.until(lambda event: event["type"] == "session")["session_id"]
            client.until(lambda event: event["type"] == "done" and event.get("id") == id)
            return client, session

        client = None
        try:
            report = {}
            if saved:
                snapshot = json.loads(saved.read_bytes())
                snapshot["working_dir"] = str(work)
                directory = jhome / "sessions"
                directory.mkdir(mode=0o700)
                (directory / f"{snapshot['id']}.json").write_text(json.dumps(snapshot))
            start()
            if saved:
                with_saved = Client(sock)
                try:
                    panel = command(with_saved, "session_context_breakdown", "context_breakdown",
                                    session_id=snapshot["id"], include_snapcompact=True)
                finally:
                    with_saved.close()
                assert panel["session_id"] == snapshot["id"] and panel.get("conversation"), panel
                report["saved_context_conversation"] = panel["conversation"]["parts"]
                report["saved_context_categories"] = panel["categories"]
                (output / "saved-context.json").write_text(json.dumps(report))
            client, coordinator = attach()
            command(client, "message", content="Initialize the isolated checkpoint.")
            client.close()
            client = None
            stop()
            checkpoint(jhome, coordinator)
            if not expect_old:
                seed_reminder_digest(jhome, coordinator)
            start()
            client, resumed = attach(coordinator)
            assert resumed == coordinator, "reattach selected a different coordinator"
            if not expect_old:
                client.until(lambda event: event.get("type") == "soft_interrupt_injected"
                             and event.get("display_role") == "wake:5")
                client.until(lambda event: event.get("type") == "done")
                digest = next(message["content"] for request in provider.requests for message in request
                              if isinstance(message.get("content"), str) and DIGEST_MEMBER in message["content"])
                assert digest.count(f"{DIGEST_MEMBER} running") == 1, digest
                assert DIGEST_TASK in digest and DIGEST_TAIL not in digest, digest
            for skill in SKILLS:
                command(client, "runtime_command", "runtime_command_result", command="mode", args=["toggle", skill])
            workers = []
            for index in range(3):
                event = command(client, "comm_spawn", "comm_spawn_response", session_id=coordinator,
                                working_dir=str(work), label=f"wire-worker-{index}", spawn_mode="headless",
                                initial_message=f"REMINDER_WIRE_WORKER_{index}")
                workers.append(event["new_session_id"])

            provider.release_workers.set()
            for turn in range(1, 41):
                if turn in (5, 15, 25):
                    # These waits time out on ready workers and re-emit the same reports.
                    command(client, "comm_await_members", "comm_await_members_response",
                            session_id=coordinator, session_ids=workers, mode="all", target_status=["stopped"],
                            timeout_secs=2, background=True, notify=True, wake=True)
                    client.until(lambda event: event.get("scope") == "swarm_await"
                                 or "Swarm await finished" in str(event.get("message", "")))
                command(client, "message", content=f"REMINDER_WIRE_TURN_{turn}", active_skill=SKILLS[0])
            return {**report, **verify_requests(provider.requests, expect_old, work)}
        finally:
            provider.release_workers.set()
            (output / "wire.jsonl").write_text("".join(json.dumps(row) + "\n" for row in provider.requests))
            if client:
                client.close()
            try:
                stop()
            finally:
                log.close()
                provider.shutdown()
                provider.server_close()


def verify_requests(requests, expect_old, work):
    root = []
    workers = set()
    updates = set()
    turns = set()
    delivered = set()
    for request in requests:
        users = [m.get("content") for m in request if m.get("role") == "user"]
        users = [TIMESTAMP.sub("", t, count=1) for t in users if isinstance(t, str)]
        plain = "\n".join(users)
        if worker := WORKER.search(plain):
            workers.add(int(worker[1]))
            continue
        if not (user_turns := TURN.findall(plain)):
            continue
        turns.add(int(user_turns[-1]))
        assert [int(turn) for turn in user_turns] == list(range(1, int(user_turns[-1]) + 1)), user_turns
        root.append((request, users))
        updates.update(m.get("tool_call_id") for m in request if m.get("role") == "tool"
                       and str(m.get("tool_call_id")).startswith("call_reminder_wire_"))
        if not expect_old:
            copies = report_deliveries(users)
            assert all(count == 1 for count in copies.values()), copies
            assert delivered.issubset(copies), (delivered, copies)
            delivered.update(copies)
            for skill in SKILLS:
                assert plain.count(f"BODY_{skill}") == 1, (user_turns[-1], skill)
            plans = [t for t in users if any(header in t for header in PLAN_HEADERS)]
            assert len(plans) == int(bool(updates)), (user_turns[-1], len(plans), len(updates))
            if updates:
                assert f"wire-task-{len(updates):02d}" in plans[0], (user_turns[-1], len(updates))
    assert len(turns) == 40, len(turns)
    assert len(workers) == 3, len(workers)
    assert len(updates) == 30, len(updates)
    assert any("Isolated reminder acceptance checkpoint" in text for _, users in root for text in users), (
        "no request used the seeded checkpoint"
    )
    binary = work / "estimate"
    compile_estimator(binary)
    final = root[-1][1]
    reminder_rows = [t for t in final if t.startswith(("<system-reminder>", "🐝 **Swarm await"))
                     or (t.startswith("Agent ") and "\n\nFinal response:\n" in t)]
    tokens = estimate(binary, "fake-model", [[("text-block", t)] for t in reminder_rows])
    counts = Counter()
    for text, charge in zip(reminder_rows, tokens, strict=True):
        counts[reminder_kind(text)] += charge
    awaits = [text for text in final if text.startswith("🐝 **Swarm await finished**")]
    output_reports = Counter(re.findall(r"WORKER_RESULT_(\d+)", "\n".join(awaits)))
    all_reports = report_deliveries(final)
    assert len(awaits) == 3, len(awaits)
    assert set(all_reports) == {"0", "1", "2"}, all_reports
    if not expect_old:
        assert set(all_reports.values()) == {1}, all_reports
    pieces = [[("text-block", m["content"]) for m in request if isinstance(m.get("content"), str)]
              for request, _ in root]
    text_input = estimate(binary, "fake-model", pieces)
    return {"turns": len(turns), "workers": len(workers), "todo_updates": len(updates),
            "coordinator_requests": len(root), "await_notices": len(awaits), "await_reports": output_reports,
            "all_report_deliveries": all_reports,
            "final_reminder_tokens": counts, "final_wire_text_estimate": text_input[-1],
            "cumulative_wire_text_estimate": sum(text_input), "cache_usage": "not emitted by fixture"}


def report_deliveries(user_rows):
    report_rows = [text for text in user_rows if text.startswith("🐝 **Swarm await")
                   or (text.startswith("Agent ") and "\n\nFinal response:\n" in text)]
    return Counter(re.findall(r"WORKER_RESULT_(\d+)", "\n".join(report_rows)))


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--after", type=Path)
    parser.add_argument("--before", type=Path)
    parser.add_argument("--evidence", type=Path, required=True)
    parser.add_argument("--session", type=Path, help="Read-only snapshot to inspect on the same isolated daemon")
    parser.add_argument("--max-reminders", type=int, help="Exclusive limit for the after artifact's saved reminder bucket")
    args = parser.parse_args()
    if not (args.before or args.after):
        parser.error("specify --before, --after or both")
    if args.max_reminders is not None and not (args.after and args.session):
        parser.error("--max-reminders needs --after and --session")
    for path, name in [(args.after, "after"), (args.before, "before")]:
        if path is not None:
            output = args.evidence / name
            output.mkdir(mode=0o700, parents=True, exist_ok=True)
            result = run(path, output, name == "before", args.session)
            if name == "after" and args.max_reminders is not None:
                actual = next(part["tokens"] for part in result["saved_context_conversation"]
                              if part["kind"] == "reminders")
                assert actual < args.max_reminders, (actual, args.max_reminders)
            print(json.dumps({name: result}), flush=True)


if __name__ == "__main__":
    main()
