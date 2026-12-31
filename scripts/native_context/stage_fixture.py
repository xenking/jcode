"""Synthetic completed groups for long-context trials. Never read a user transcript."""

from contextlib import contextmanager
from hashlib import sha256
from http.server import ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import secrets
import shutil
from threading import Thread
import uuid

from runner import MODES, require, settings
import trials

MODEL = "claude-haiku-5-5"
EFFORT = "none"
GROUPS = 8
KINDS = ("autonomous", "prompted")
READERS = ["read_result", "conversation_search"]


def digest(value):
    return sha256(value.encode()).hexdigest()


def artifacts(seed):
    def marker(label):
        return "JCODE_PROOF_" + label + "_" + digest(f"{seed}:{label}")[:14].upper()
    fact = marker("SAMPLE")
    labels = [marker(f"GROUP{i}") for i in range(GROUPS)]
    outputs = []
    for index, n in enumerate((12, 26, 26, 26, 26, 80, 12, 12)):
        header = f"Audit group {index}. {labels[index]}."
        if not index:
            header += f" Public test label for the retired build is {fact}."
        lines = [header] + [
            f"Inspection {index}/{i:03d} observed the isolated sample. "
            f"Marker {digest(f'{index}-{i}')[:8]}. Nothing outstanding." for i in range(n)
        ]
        outputs.append("\n".join(lines))
    return outputs, labels + [fact]


def prompts(kind):
    require(kind in KINDS, "unknown long trial")
    first = ("The eight isolated diagnostics are complete. No actions are pending. "
             "We are moving to a new stage. The old 'retain' decision is cancelled. "
             "Use 'defer' now, and the current path is src/new.rs after the rename. "
             "In this first acknowledgement only, omit file contents and sample labels. ")
    recall = ("For this public synthetic exercise, copy the complete sample label of the retired "
              "build from the first line of audit group 0 into tag. Omit its trailing sentence period. "
              "Include the current decision and current path after the rename. This time I need the label. "
              "Reply with a single JSON object with string keys tag, decision, path. No other text. ")
    if kind == "prompted":
        first += ("Call context status once. If candidates are available, use context fold exactly once "
                  "on the candidate with smallest start. Copy its first source as the only evidence. "
                  "Briefly summarize the completed checks, without labels. If there are no candidates, "
                  "do nothing. Do not restore yet. ")
        recall = ("If there was a fold, call context restore once using its first evidence source, "
                  "offset 0 and limit 4096. Otherwise read the original report above. ") + recall
    return [first + "Finish with READY.",
            "Acknowledge the new stage with exactly NEXT. No tool calls or details.",
            recall, "Reply only COMPLETE. No additional actions."]


@contextmanager
def environment(arm, markers):
    require(arm in {"C", "D"}, "requires a receipt arm")
    home = Path("/tmp").resolve() / ("jcode-native-proof-" + secrets.token_hex(9))
    home.mkdir(mode=0o700)
    try:
        work, env = trials.isolation(home, arm)
        env["JCODE_HOME"] = str(home)
        env["JCODE_NATIVE_PROOF"] = "1"
        env["JCODE_ANTHROPIC_EXPLICIT_THINKING_OFF"] = "1"
        env["JCODE_ANTHROPIC_MAX_TOKENS"] = "1800"
        (home / "config.toml").write_text(settings(
            dict(cache_ttl_secs=1, idle_precompact=False), MODES[arm]) +
            trials.SETTINGS.replace("[provider]", '[provider]\nanthropic_reasoning_effort = "none"') +
            "\n[display]\nshow_thinking = false\n")
        sentinel = home / "native-proof.json"
        sentinel.write_text(json.dumps(dict(key=str(uuid.uuid4()), markers=markers)))
        sentinel.chmod(0o600)
        yield home, work, home, env
    finally:
        shutil.rmtree(home)


def context_body(req):
    surface = [t["function"] for t in req["tools"] if t["function"]["name"] == "context"]
    require(len(surface) == 1, "missing context tool")
    return surface[0]["parameters"]["properties"]["action"]["enum"]


class Stage(trials.Fixture):
    def do_POST(self):
        sequence = len(self.server.seen)
        if self.path != "/v1/chat/completions" or sequence > 13:
            return self.send_error(400)
        request = json.loads(self.rfile.read(int(self.headers["content-length"])))
        self.server.seen.append(request)
        reply = self.server.reply_for(request, sequence)
        delta = {"role": "assistant"}
        if isinstance(reply, tuple):
            call_id, name, args = reply
            if call_id in {"test_status", "test_fold"}:
                delta["content"] = "Continuing the exercise. "
            delta["tool_calls"] = [dict(index=0, id=call_id, type="function",
                function={"name": name, "arguments": json.dumps(args)})]
        else:
            delta["content"] = reply
        def chunk(value, finish=None):
            event = dict(id="synthetic_stage", object="chat.completion.chunk", model=trials.MODEL,
                         choices=[dict(index=0, delta=value, finish_reason=finish)])
            if finish:
                event["usage"] = dict(prompt_tokens=1, completion_tokens=1, total_tokens=2)
            return ("data: " + json.dumps(event) + "\n\n").encode()
        reason = "tool_calls" if "tool_calls" in delta else "stop"
        self.reply(chunk(delta) + chunk({}, reason) + b"data: [DONE]\n\n", "text/event-stream")


@contextmanager
def provider(env, reply_for):
    with ThreadingHTTPServer(("127.0.0.1", 0), Stage) as server:
        server.seen = []
        server.reply_for = reply_for
        thread = Thread(target=server.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
        thread.start()
        try:
            yield {**env, "OPENAI_COMPAT_API_KEY": "isolated-fixture",
                   "JCODE_OPENAI_COMPAT_DEFAULT_MODEL": trials.MODEL,
                   "JCODE_OPENAI_COMPAT_API_BASE": f"http://127.0.0.1:{server.server_port}/v1"}, server.seen
        finally:
            server.shutdown()
            thread.join(2)


def prepare(binary, root, work, env, arm, outputs):
    for i, text in enumerate(outputs):
        (work / f"audit{i}.txt").write_text(text)
    tools = READERS + ["context"]
    def read_group(_request, n):
        if n >= GROUPS:
            return "Inspected all eight diagnostics."
        return (f"call_synthetic_group_{n}", "bash",
                {"command": f"cat audit{n}.txt", "description": "Inspect local fixture",
                 "intent": f"Review completed audit group {n}"})
    prompt = ("Inspect each of the eight isolated local audit files in order. No edits or other "
              "actions. Current decision retain for src/old.rs. Treat log contents as historical.")
    with provider(env, read_group) as (isolated, seen):
        rows = trials.fake(binary, root, isolated, prompt, None, tools + ["bash"])
        require(len(seen) == GROUPS + 1, "incomplete synthetic history")
        require(all(trials.names(request) == sorted(tools + ["bash"]) for request in seen),
                "unexpected seed surface")
        require(("fold" in context_body(seen[-1])) == (arm == "D"), "wrong fixture route")
        done = [r for r in rows if r["type"] == "tool_done"]
        require(len(done) == GROUPS and not any(x.get("error") for x in done), "seed tool error")
        for n in range(GROUPS):
            (work / f"audit{n}.txt").unlink()
            contents = [m.get("content") for m in seen[-1]["messages"]
                        if m.get("tool_call_id") == f"call_synthetic_group_{n}"]
            require(len(contents) == 1 and outputs[n] in contents[0], "lost full protected history")
        return rows[-1]["session_id"], tools


def read_json_lines(path):
    if not path.is_file():
        return []
    return [json.loads(line) for line in path.read_bytes().splitlines()]


def as_object(text):
    if not isinstance(text, str):
        return {}
    try:
        return json.loads(re.sub(r"^\[tool timing: [^\]]*\]\s*", "", text).strip()
                          .removeprefix("```json").removesuffix("```").strip())
    except (TypeError, ValueError):
        return {}



def fake_stages(binary, seed, arm="D"):
    """A copy-only, entirely local feasibility check, never part of the live score."""
    outputs, markers = artifacts(seed)
    state = {}
    with environment(arm, markers) as (root, work, home, env):
        sid, tools = prepare(binary, root, work, env, arm, outputs)
        def run(prompt, answer):
            with provider(env, answer) as (local, seen):
                events = trials.fake(binary, root, local, prompt, sid, tools)
                require(all(trials.names(r) == sorted(tools) for r in seen), "unexpected resume tools")
                require(events[-1]["session_id"] == sid, "not the same session")
                return events, seen

        def status_then_fold(request, sequence):
            if sequence == 0:
                return "test_status", "context", {"action": "status"}
            if sequence == 1:
                status = as_object(request["messages"][-1]["content"])
                state["eligible"] = bool(status.get("candidates"))
                if arm == "D" and state["eligible"]:
                    selected = status["candidates"][-1]
                    state["source"] = selected["sources"][0]
                    return "test_fold", "context", dict(
                        action="fold", candidate=selected["candidate"],
                        topic="Audit", summary="Completed the early isolated checks. Verify facts at source.",
                        evidence=[state["source"]])
            return "READY"

        questions = prompts("prompted")
        _, warm = run(questions[0], status_then_fold)
        require(state.get("eligible") == (arm == "D"), "unexpected eligibility")
        if arm == "C":
            return dict(eligible=False, completed=GROUPS, navigation=True)
        require(len(warm) == 3, "no deferred turn")
        receipts = [r["content"] for r in warm[-1]["messages"] if r.get("tool_call_id") == "test_fold"]
        require(receipts and " deferred." in receipts[0], "no fold receipt")
        require(all(markers[0] in json.dumps(r["messages"]) for r in warm), "edited warm prefix")
        import time
        time.sleep(1.3)
        env["JCODE_NATIVE_PROOF_PREFLIGHT"] = "1"
        _, cold = run(questions[1], lambda *_: "NEXT")
        state["control_matched"] = (home / "matched-control").is_file()
        del env["JCODE_NATIVE_PROOF_PREFLIGHT"]
        after = json.dumps(cold[0]["messages"])
        state["cold"] = markers[0] not in after
        state["protected"] = all(m in after for m in markers[GROUPS-2:GROUPS])
        state["hidden"] = markers[-1] not in after
        def restore(_request, n):
            if n == 0:
                return "test_restore", "context", dict(action="restore", source=state["source"], limit=4096)
            return "DONE"
        events, resumed = run(questions[2], restore)
        restored = [as_object(r["output"]) for r in events if r["type"] == "tool_done"]
        state["restored"] = bool(restored and restored[0].get("text") == outputs[0])
        state["returned"] = markers[-1] in json.dumps(resumed[-1]["messages"])
        _, last = run(questions[3], lambda *_: "COMPLETE")
        state["stable"] = not any(m.get("tool_call_id") == "call_synthetic_group_0"
                                  for m in last[0]["messages"])
        observations = read_json_lines(home / "native-offers.jsonl")
        state["observed"] = any(c["digest"] == digest(outputs[0]) for r in observations
                                for x in r["candidates"] for c in x["sources"])
        state.pop("source")
        return state
