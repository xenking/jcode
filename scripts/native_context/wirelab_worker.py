"""Drive a real local headless task worker through the daemon subscription protocol."""
from contextlib import contextmanager
import json
from pathlib import Path
import socket
import subprocess
import tempfile
import time

import matrix
import trials
from runner import require
from wirelab_provider import packed, provider, result

MARKER = "[wirelab:worker]"
CALLS = ("wirelab_left", "wirelab_right")


def wait(predicate, reason, timeout=30):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        found = predicate()
        if found:
            return found
        time.sleep(0.05)
    raise ValueError(reason)


@contextmanager
def daemon(binary, root, env):
    argv = [str(binary), "--no-update", "--no-selfdev", "--provider", "openai-compatible",
            "--model", trials.MODEL, "--socket", env["JCODE_SOCKET"], "serve"]
    with (root / "daemon.log").open("w+") as log:
        with subprocess.Popen(argv, cwd=root / "work", env=env, stdin=subprocess.DEVNULL,
                              stdout=log, stderr=log) as process:
            try:
                wait(lambda: process.poll() is not None or Path(env["JCODE_SOCKET"]).is_socket(),
                     "private daemon socket did not appear")
                require(process.poll() is None, "private daemon exited at startup")
                yield env["JCODE_SOCKET"]
            finally:
                if process.poll() is None:
                    process.terminate()
                    try:
                        process.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait()


def turn(path, work, tools, prompt):
    with socket.socket(socket.AF_UNIX) as conn:
        conn.settimeout(90)
        conn.connect(path)
        with conn.makefile("rb") as stream:
            def send(value):
                conn.sendall(packed(value) + b"\n")

            def done(request_id):
                session = None
                for _ in range(1000):
                    row = json.loads(stream.readline())
                    if row["type"] == "session":
                        session = row["session_id"]
                    require(row["type"] != "error", f"daemon error: {row}")
                    if row["type"] == "done" and row["id"] == request_id:
                        return session
                raise ValueError("daemon sent too many events")

            send(dict(type="subscribe", id=1, working_dir=str(work), tool_allowlist=tools))
            session = done(1)
            require(session, "daemon did not assign coordinator session")
            send(dict(type="message", id=2, content=prompt))
            done(2)
            return session


def saved_worker(root, sid):
    for path in (root / "data/sessions").glob("*.json"):
        try:
            session = json.loads(path.read_bytes())
        except (FileNotFoundError, ValueError):
            continue
        if session.get("parent_id") == sid and session.get("agent_profile") == "task":
            journal = path.with_suffix(".journal.jsonl")
            if "WORKER_DONE" in json.dumps(session) or journal.exists() and b"WORKER_DONE" in journal.read_bytes():
                return path.stem
    return None


def run(binary, arm, scorer):
    # Import the shared observations here so importing the CLI never starts a daemon.
    from wirelab import TOOLS, configure, digest, foreign_answer, grep, observe, original, reader, traces_for, verify_denial

    with tempfile.TemporaryDirectory(prefix="jwl-", dir="/tmp") as directory:
        root = Path(directory)
        work, env = configure(root, arm, scorer)
        with (root / "data/config.toml").open("w") as config:
            route = f"openai-compatible:{trials.MODEL}"
            config.write(arm.config({}) + trials.SETTINGS.split("[tools]")[0]
                         + "[tools]\n" + trials.SCORER_FOREGROUND
                         + f'\n[agents]\nswarm_model = "{route}"\nswarm_model_allowlist = ["{route}"]\n')

        # Both globs include the same fixture. Their second alternative is a
        # real captured goal, unlike the free-form intent (ignored by design).
        goals = (50, 73)
        def worker_grep(call, goal):
            key, tool, args = grep(call, goal)
            args["glob"] = "{lease.rs,marker_%03d}" % goal
            return key, tool, args

        def answer(request):
            if any(m["role"] == "user" and MARKER in m["content"] for m in request["messages"]):
                if result(request, CALLS[0]) is not None:
                    return "WORKER_DONE"
                return [worker_grep(call, goal) for call, goal in zip(CALLS, goals)]
            if result(request, "wirelab_spawn") is not None:
                return "COORDINATOR_DONE"
            return [("wirelab_spawn", "swarm", dict(
                action="spawn", isolation="shared", spawn_mode="headless", profile="task",
                label="wirelab-worker", prompt=f"{MARKER} Check the two lease intents.",
                intent="Dispatch the synthetic grep witness", tools=TOOLS,
            ))]

        with provider(env, answer) as (local, seen):
            with daemon(binary, root, local) as path:
                sid = turn(path, work, [*TOOLS, "swarm"], "[wirelab:spawn] Start the synthetic task worker.")
                def final_wire():
                    return next((wire for wire in seen if all(result(wire["body"], call) is not None
                                                              for call in CALLS)), None)
                wire = wait(final_wire, "worker did not send both grep results to the provider")
                worker = wait(lambda: saved_worker(root, sid), "daemon did not persist the assigned task worker")
                observations = [observe(wire, arm, call, goal, worker_grep)
                                for call, goal in zip(CALLS, goals)]
                if arm.rank == "L":
                    from witness_grep import observed_lines
                    for current, goal, other in zip(observations, goals, reversed(goals)):
                        visible = observed_lines(current["result"])
                        require(goal in visible and other not in visible,
                                "parallel lexical calls failed to isolate their captured goals")
                originals = [original(root, worker, observation["result"]) for observation in observations]
                require(len({digest(body) for body, _ in originals}) == 1, "parallel calls changed the original")
                handles = {handle for _, handle in originals}
                require(len(handles) == 1 and None not in handles, "worker original handle missing")
                handle = handles.pop()

        page_answer, restored = reader(handle)
        with provider(env, page_answer) as (local, _):
            # A separate CLI process loads the daemon worker's persisted session.
            resumed = trials.fake(binary, root, local, "Read the worker artifact again.", worker, TOOLS)
        require(resumed[-1]["session_id"] == worker and bytes(restored) == originals[0][0],
                "restart did not recover worker-owned original")
        with provider(env, foreign_answer(handle)) as (local, denied):
            returned = trials.fake(binary, root, local, "Check whether the coordinator owns the worker artifact.", sid, TOOLS)
        require(returned[-1]["session_id"] == sid, "coordinator session missing after restart")
        verify_denial(denied[-1]["body"])
        trace = traces_for(root, arm, scorer)
        require(all(set(observation["tools"]) == set(TOOLS) for observation in observations),
                "worker's advertised tools differ from the explicit grant")
        if arm.rank != "0":
            ranked = [row for row in trace if row.get("requested") == matrix.RANKING[arm.rank]]
            require(len({row["identity"]["tool_call"] for row in ranked}) == 2,
                    "parallel worker calls did not produce separate selection decisions")
        return dict(agent_profile="task", parent_isolated=True, restart_read_bytes=len(restored),
                    original_sha256=digest(bytes(restored)), observations=observations, trace=trace)
