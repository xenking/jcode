#!/usr/bin/env python3
"""Prove the supervised daemon start against a private runtime.

Launch a run first (it stays up, and its daemon plays the part of one a client
started):

    V=.jcode/skills/verify-jcode/scripts/verify-jcode
    "$V" launch --binary "$BINARY" --evidence "$E"
    python3 scripts/accept-daemon-supervision.py --evidence "$E"
    "$V" cleanup --evidence "$E"

launchd cannot be used here without installing an agent, so a small loop plays
its KeepAlive: it restarts the supervised `jcode serve` whenever it exits, after
a short throttle. Everything else is the real binary on a private socket and
home with the loopback fake provider.

Checks, in order:
  1. Another daemon owns the socket: the supervised start waits and does not
     fight it.
  2. The owner's daemon is killed by SIGTERM with no owner stop: the supervised
     start becomes the daemon without anyone typing.
  3. The owner runs `jcode server stop --force`: KeepAlive restarts the
     process, and the restarted process stays down.
  4. A client starts a daemon, as Desktop would: exactly one daemon answers,
     and the supervised process keeps waiting.
  5. That daemon is killed by SIGTERM: the supervised start takes over again.
"""
import argparse
import importlib.machinery
import importlib.util
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import threading
import time

REPO = Path(__file__).resolve().parents[1]
THROTTLE = 1.0
POLL = 5.0


def load_harness():
    path = REPO / ".jcode/skills/verify-jcode/scripts/verify-jcode"
    sys.path.insert(0, str(path.parent))
    loader = importlib.machinery.SourceFileLoader("verify_jcode_helper", str(path))
    spec = importlib.util.spec_from_loader(loader.name, loader)
    module = importlib.util.module_from_spec(spec)
    loader.exec_module(module)
    return module


class KeepAlive:
    """The part of launchd this proof needs: restart on every exit."""

    def __init__(self, argv, env, cwd, log):
        self.argv, self.env, self.cwd, self.log = argv, env, cwd, log
        self.child = None
        self.starts = 0
        self.exits = []
        self.stop = threading.Event()
        self.thread = threading.Thread(target=self.run, daemon=True)

    def run(self):
        while not self.stop.is_set():
            with open(self.log, "ab") as out:
                self.child = subprocess.Popen(
                    self.argv, env=self.env, cwd=self.cwd, stdin=subprocess.DEVNULL,
                    stdout=out, stderr=subprocess.STDOUT, start_new_session=True)
            self.starts += 1
            code = self.child.wait()
            self.exits.append(code)
            self.stop.wait(THROTTLE)

    def begin(self):
        self.thread.start()

    def end(self):
        self.stop.set()
        if self.child and self.child.poll() is None:
            os.killpg(self.child.pid, signal.SIGKILL)
        self.thread.join(10)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--evidence", required=True)
    args = parser.parse_args()
    helper = load_harness()
    h = helper.Harness(args.evidence)
    require, wait_for, alive = helper.require, helper.wait_for, helper.alive
    socket_path = h.root / "app.sock"
    serve = [h.binary, "--no-update", "--no-selfdev", "--provider", "openai-compatible",
             "--model", "fake-model", "--debug-socket", "--socket", socket_path, "serve"]
    receipt = {}

    def stop_records():
        return list((h.root / "data").glob("owner-stop-*.json"))

    def server_id():
        try:
            return h.debug("server:info")["id"]
        except (OSError, RuntimeError, ValueError):
            return None

    def daemon_pid():
        return h.state["processes"]["server"]["pid"]

    # An attached terminal restarts a daemon that goes away. That is a client
    # start, which step 4 covers, so close it for the earlier steps.
    h.tmux("kill-session", "-t", "verify")
    wait_for(lambda: not alive(h.state["processes"]["tmux"]["pid"]), "terminal shutdown", 10)
    first = wait_for(server_id, "the run's own daemon")
    first_pid = daemon_pid()
    keepalive = KeepAlive([str(x) for x in serve], dict(h.env, JCODE_SERVE_SUPERVISED="1"),
                          h.root / "workspace", h.evidence / "supervised.log")
    try:
        # 1. Another daemon owns the socket.
        keepalive.begin()
        time.sleep(POLL + 3)
        require(keepalive.starts == 1 and keepalive.exits == [],
                f"The supervised start did not wait: starts={keepalive.starts} exits={keepalive.exits}")
        require(server_id() == first and alive(first_pid), "The supervised start disturbed the daemon")
        receipt["1_waits_beside_a_live_daemon"] = {"daemon": first, "supervised_pid": keepalive.child.pid}

        # 2. Killed by something other than the owner: it comes back by itself.
        os.killpg(first_pid, signal.SIGTERM)
        wait_for(lambda: not alive(first_pid), "the first daemon's exit", 20)
        second = wait_for(lambda: (i := server_id()) and i != first and i, "supervised takeover",
                          POLL + 30)
        supervised_pid = keepalive.child.pid
        receipt["2_restarts_after_an_external_kill"] = {"old": first, "new": second,
                                                          "pid": supervised_pid}
        require(not stop_records(), "An external kill left an owner stop record")

        # 3. The owner stops it: KeepAlive restarts the process, which stays down.
        starts_before = keepalive.starts
        stop = subprocess.run([str(h.binary), "--no-update", "--no-selfdev", "--socket", str(socket_path),
                               "server", "stop", "--force"], env=h.env, capture_output=True, text=True,
                              timeout=60)
        require(stop.returncode == 0, f"server stop failed: {stop.stdout} {stop.stderr}")
        wait_for(lambda: keepalive.starts > starts_before, "KeepAlive restart after the owner stop", 20)
        time.sleep(POLL + 5)
        require(server_id() is None, "The owner's stop was undone by the restart")
        require(stop_records(), "The held restart consumed the owner stop record")
        require(keepalive.child.poll() is None, "The held supervised process exited")
        receipt["3_owner_stop_stays_down"] = {"restarts": keepalive.starts - starts_before,
                                                "exit_codes": keepalive.exits}

        # 4. A client starts a daemon, as Desktop does. One daemon, no fight.
        client_daemon = h.spawn("server", serve)
        third = wait_for(lambda: (i := server_id()) and i != second and i, "the client's daemon", 40)
        starts_now = keepalive.starts
        time.sleep(POLL + 3)
        require(keepalive.starts == starts_now and keepalive.child.poll() is None,
                "The supervised process fought the client's daemon")
        require(server_id() == third, "The daemon changed while the supervised process waited")
        require(not stop_records(), "The client's start did not consume the owner stop record")
        receipt["4_one_daemon_with_a_client_start"] = {"daemon": third, "pid": client_daemon.pid}

        # 5. That daemon is killed by something else: supervision takes over again.
        os.killpg(client_daemon.pid, signal.SIGTERM)
        wait_for(lambda: client_daemon.poll() is not None, "the client daemon's exit", 20)
        fourth = wait_for(lambda: (i := server_id()) and i != third and i,
                          "supervised takeover after the client's daemon died", POLL + 30)
        receipt["5_takes_over_again"] = {"old": third, "new": fourth}
    finally:
        keepalive.end()
        (h.evidence / "daemon-supervision.json").write_text(json.dumps(receipt, indent=2) + "\n")
    print(json.dumps(receipt, indent=2))


if __name__ == "__main__":
    main()
