#!/usr/bin/env python3
"""Drive a private daemon, never a default socket or credential store."""

import argparse
import contextlib
import json
import os
from pathlib import Path
import select
import socket
import struct
import subprocess
import time
import uuid


def framed(value):
    body = json.dumps(value, separators=(",", ":")).encode()
    return struct.pack(">I", len(body)) + body


def unix_socket(path):
    conn = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    conn.settimeout(8)
    conn.connect(path)
    return conn


def read_exact(file, size):
    data = file.read(size)
    assert len(data) == size, "truncated frame"
    return data


@contextlib.contextmanager
def local(path, token_file, request):
    with unix_socket(path) as conn, conn.makefile("rb") as body:
        conn.sendall(framed(Path(token_file).read_text().strip()) + framed(request))

        def receive():
            size = struct.unpack(">I", read_exact(body, 4))[0]
            assert 0 < size <= 1 << 20
            return json.loads(read_exact(body, size))

        yield receive


def isolated_env(root):
    root = Path(root).resolve()
    env = os.environ.copy()
    for key, leaf in {"HOME": "home", "JCODE_HOME": "data", "JCODE_RUNTIME_DIR": "run", "TMPDIR": "tmp"}.items():
        path = root / leaf
        path.mkdir(exist_ok=True, mode=0o700)
        assert path.resolve().is_relative_to(root)
        env[key] = str(path)
    env["JCODE_TEST_SESSION"] = "1"
    return env


@contextlib.contextmanager
def remote(probe, target, home, request):
    env = isolated_env(home)
    with subprocess.Popen([probe, target], env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0) as proc:
        proc.stdin.write(json.dumps(request).encode() + b"\n")
        proc.stdin.close()
        pending = bytearray()

        def receive():
            deadline = time.monotonic() + 20
            while b"\n" not in pending:
                remaining = deadline - time.monotonic()
                assert remaining > 0 and select.select([proc.stdout], [], [], remaining)[0], "iroh reply deadline"
                data = os.read(proc.stdout.fileno(), 65536)
                assert data, "iroh stream closed before a reply"
                pending.extend(data)
            line, _, rest = pending.partition(b"\n")
            pending[:] = rest
            return json.loads(line)

        try:
            yield receive
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()


def call(connect, request):
    with connect(request) as receive:
        return receive()


def ensure(connect):
    request = dict(type="ensure_swarm", op=uuid.uuid4().hex, mission="main", spec={})
    reply = call(connect, request)
    assert reply["type"] == "ensured", reply
    assert call(connect, request) == reply
    return reply["swarm"]


def next_event(receive):
    while True:
        item = receive()["item"]
        if item["kind"] != "heartbeat":
            assert item["kind"] != "gap", item
            return item


def live(connect, other, seats, marker):
    swarm = ensure(connect)
    snapshot = call(connect, dict(type="inspect", swarm=swarm))
    assert len(snapshot["seats"]) == seats, snapshot
    assert call(other, dict(type="inspect", swarm=swarm)) == {"type": "refused", "reason": "not_visible"}
    seat = snapshot["seats"][0]["id"]
    submit = dict(type="submit", op=uuid.uuid4().hex, seat=dict(swarm=swarm, seat=seat),
                  command=dict(kind="send", text=marker))
    subscribe = dict(type="subscribe", swarm=swarm, after=snapshot["cursor"])
    with connect(subscribe) as witness:
        with connect(subscribe) as interrupted:
            receipt = call(connect, submit)
            assert receipt["outcome"]["kind"] == "receipt", receipt
            assert call(connect, submit) == receipt
            first = next_event(interrupted)
            assert first == next_event(witness), first
            assert first["seat"] == seat and first["status"] == "running", first
        subscribe["after"] = first["cursor"]
        with connect(subscribe) as resumed:
            after = next_event(resumed)
            assert after == next_event(witness), after
            assert after["seat"] == seat and after["status"] == "ready", after
            assert first["cursor"] < after["cursor"], (first, after)
    print(json.dumps(dict(status="pass", swarm=swarm, seats=seats, first=first, after=after, marker=marker)), flush=True)


def native_seats(path, cwd, count):
    # These owner-side fixture connections never send anything to governance.
    # Each seat is hosted by the real daemon and remains attached during proof.
    with contextlib.ExitStack() as stack:
        for i in range(count):
            conn = stack.enter_context(unix_socket(path))
            body = stack.enter_context(conn.makefile("rb"))
            conn.sendall(json.dumps(dict(type="subscribe", id=1, working_dir=cwd, client_name="governance-probe")).encode() + b"\n")
            sid = None
            while not sid:
                event = json.loads(body.readline())
                if event["type"] == "session":
                    sid = event["session_id"]
            conn.sendall(b'{"type":"set_feature","id":2,"feature":"swarm","enabled":true}\n')
            while True:
                event = json.loads(body.readline())
                if event.get("id") == 2 and event["type"] == "done":
                    break
                assert event["type"] != "error", event
            print(json.dumps(dict(seat=i + 1, sid=sid)), flush=True)
        while True:
            time.sleep(30)


def baseline(path):
    with unix_socket(path) as conn, conn.makefile("rb") as body:
        conn.sendall(b'{"type":"debug_command","id":1,"command":"swarm_status","session_id":null}\n')
        reply = json.loads(body.readline())
        assert reply["ok"], reply
        return json.loads(reply["output"])


def measure(baseline_path, connect):
    import statistics

    swarm = ensure(connect)

    def batch(read):
        timings = []
        for i in range(55):
            start = time.perf_counter_ns()
            count = len(read())
            elapsed = (time.perf_counter_ns() - start) / 1e6
            assert count == 20, count
            if i >= 5:
                timings.append(elapsed)
        return timings

    samples = dict(baseline=[], inspect=[])
    for _ in range(5):
        samples["baseline"].extend(batch(lambda: baseline(baseline_path)))
        samples["inspect"].extend(batch(lambda: call(connect, dict(type="inspect", swarm=swarm))["seats"]))
    for name, values in samples.items():
        median = statistics.median(values)
        print(json.dumps(dict(path=name, n=len(values), min_ms=min(values), median_ms=median, max_ms=max(values))))
        if name == "inspect":
            assert median <= 100, "inspect median above 100 ms"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=("seed", "local", "iroh", "measure"))
    parser.add_argument("--socket")
    parser.add_argument("--cwd")
    parser.add_argument("--token-file")
    parser.add_argument("--other")
    parser.add_argument("--seats", type=int, default=1)
    parser.add_argument("--marker", default="governance-proof")
    parser.add_argument("--target-file")
    parser.add_argument("--probe")
    parser.add_argument("--probe-home")
    parser.add_argument("--baseline")
    args = parser.parse_args()
    if args.mode == "seed":
        native_seats(args.socket, args.cwd, args.seats)
    elif args.mode == "local":
        live(lambda request: local(args.socket, args.token_file, request),
             lambda request: local(args.socket, args.other, request), args.seats, args.marker)
    elif args.mode == "iroh":
        target = Path(args.target_file).read_text().strip()
        live(lambda request: remote(args.probe, target, args.probe_home, request),
             lambda request: remote(args.probe, target, args.other, request), args.seats, args.marker)
    else:
        measure(args.baseline, lambda request: local(args.socket, args.token_file, request))


if __name__ == "__main__":
    main()
