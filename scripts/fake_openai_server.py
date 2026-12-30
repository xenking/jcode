#!/usr/bin/env python3
"""Deterministic OpenAI-compatible provider for isolated acceptance tests.

Only the model is substituted: tests still use Jcode's HTTP client, tools,
transcripts, daemons, SSH transport and TUI. Optional file gates let a test
hold a real streamed turn while submitting /cloud, without timing sleeps.
"""
import hashlib
import json
import shlex
import os
from pathlib import Path
import re
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

LOG = os.environ.get("FAKE_LOG", "")
LABEL = os.environ.get("FAKE_LABEL", "model")
CONTROL = Path(os.environ["FAKE_CONTROL_DIR"]) if os.environ.get("FAKE_CONTROL_DIR") else None
PREMIUM_MODEL = os.environ.get("FAKE_PREMIUM_MODEL")
LOCK = threading.Lock()


def text_of(message):
    content = message.get("content") or ""
    if isinstance(content, str):
        return content
    return "\n".join(part.get("text", "") for part in content if isinstance(part, dict))


def nested_response(messages, text_of, hold):
    marker = next((match for message in messages if message.get("role") == "user"
                   if (match := re.search(r"\[e2e:nested:(root|lead|a|b):([a-z0-9_]+)\]",
                                          text_of(message)))), None)
    if marker is None:
        return None

    role, token = marker.groups()
    replies = {m.get("tool_call_id"): text_of(m) for m in messages if m.get("role") == "tool"}

    def call(step, tool, **args):
        return "", [{"id": f"call_nested_{step}", "type": "function", "function": {
            "name": tool, "arguments": json.dumps(dict(args, intent=f"Nested swarm fixture: {step}")),
        }}]

    def spawn(child, **grant):
        return call(child, "swarm", action="spawn", label=f"nested-{child}",
                    prompt=f"[e2e:nested:{child}:{token}]", spawn_mode="headless",
                    isolation={"lead": "shared", "a": "worktree", "b": "read-only"}[child],
                    **grant)

    def write(step):
        return call(step, "write", file_path=f"{token}-{role}-{step}.txt", content=f"{role} wrote\n")

    def done(lane):
        return call(f"done_{lane}", "todo", update=[{"name": f"nested-{lane}",
                    "status": "completed", "completion_confidence": "verified"}])

    readonly_tools = ["agentgrep", "apply_patch", "bash", "edit", "read", "swarm", "todo", "write"]
    if role == "root":
        if "call_nested_lead" not in replies:
            return spawn("lead", modes=["poteto-mode", "swarm"], tools=readonly_tools,
                         spawn={"depth": 1, "max_agents": 2})
        return "Nested orchestrator dispatched.", None

    if role == "lead":
        if "call_nested_write" not in replies:
            return write("write")
        if "call_nested_a" not in replies:
            return spawn("a", tools=["todo", "read", "write"], limits={"requests": 16})
        if "call_nested_b" not in replies:
            return spawn("b", tools=readonly_tools, limits={"requests": 28})
        if "call_nested_list" not in replies:
            return call("list", "swarm", action="list")
        if "call_nested_wait" not in replies:
            return call("wait", "swarm", action="await_members", mode="all", wake=True, notify=True)
        incoming = "\n".join(text_of(m) for m in messages if m.get("role") == "user")
        if not all(f"NESTED_LEAF_{leaf}_{token}" in incoming for leaf in ("a", "b")):
            return "Waiting for both workers.", None
        if "call_nested_done_lead" not in replies:
            return done("lead")
        aggregate = f"NESTED_AGGREGATE_{token}"
        if any(m.get("role") == "assistant" and text_of(m) == aggregate for m in messages):
            return "Nested work was already integrated.", None
        return aggregate, None

    if "call_nested_write" not in replies:
        return write("write")
    if "call_nested_read" not in replies:
        return call("read", "read", file_path="nested-fixture.txt")
    if role == "b":
        scratch = CONTROL.parent / "data" / "scratch" / f"{token}-report.txt"
        for step, tool, args in (
            ("grep", "agentgrep", {"query": "NESTED_REAL_READ", "glob": "nested-fixture.txt"}),
            ("bash_read", "bash", {"command": "cat nested-fixture.txt | grep NESTED_REAL_READ"}),
            ("edit", "edit", {"file_path": "nested-fixture.txt", "edits": [
                {"old_string": "NESTED_REAL_READ", "new_string": "CHANGED"}]}),
            ("patch", "apply_patch", {"patch_text": f"*** Begin Patch\n*** Add File: {token}-patch.txt\n+changed\n*** End Patch\n"}),
            ("scratch_write", "write", {"file_path": str(scratch), "content": "Draft\n"}),
            ("scratch_edit", "edit", {"file_path": str(scratch), "edits": [
                {"old_string": "Draft", "new_string": "Reviewed"}]}),
            ("scratch_patch", "apply_patch", {"patch_text": f"--- {scratch}\n+++ {scratch}\n@@ -1 +1 @@\n-Reviewed\n+Final report\n"}),
            ("worker_list", "swarm", {"action": "list"}),
            ("worker_status", "swarm", {"action": "status"}),
        ):
            if f"call_nested_{step}" not in replies:
                return call(step, tool, **args)
    if not hold(f"{token}_{role}"):
        return False
    if role == "b" and "call_nested_write_after_reload" not in replies:
        return write("write_after_reload")
    if role == "b" and "call_nested_message" not in replies:
        return call("message", "swarm", action="message", message=f"NESTED_PROGRESS_{token}")
    if f"call_nested_done_{role}" not in replies:
        return done(role)
    result = f"NESTED_LEAF_{role}_{token}"
    if role == "b" and "call_nested_finish_b" not in replies:
        return call("finish_b", "swarm", action="report", status="completed", message=result)
    return result, None


def image_sharing_response(prompt, messages, control):
    def call(step, tool, **args):
        return "", [{"id": f"call_image_share_{step}", "type": "function", "function": {
            "name": tool, "arguments": json.dumps(dict(args, intent=f"Verify image sharing: {step}")),
        }}]

    replies = {m.get("tool_call_id"): text_of(m) for m in messages if m["role"] == "tool"}
    worker = re.search(r"Spawned new agent: (session_\w+)", replies.get("call_image_share_spawn", ""))
    if "[e2e:image-share-root]" in prompt and "call_image_share_spawn" not in replies:
        ids = list(dict.fromkeys(re.findall(r"img_[0-9a-f]{32}", prompt)))
        if len(ids) == 2:
            return call("spawn", "swarm", action="spawn", isolation="shared", label="image-worker", spawn_mode="headless",
                        working_dir=str(control.parent / "work" / "worker"),
                        prompt=f"[e2e:image-share-worker] first [#{ids[0]}] second [#{ids[1]}]",
                        spawn={"depth": 1, "max_agents": 1})
    if "[e2e:image-share-worker]" in prompt:
        ids = list(dict.fromkeys(re.findall(r"img_[0-9a-f]{32}", prompt)))
        if len(ids) >= 4 and "call_image_share_nested_lane" not in replies:
            return call("nested_lane", "todo", add=[{"name": "image-leaf", "lane": "image-leaf",
                        "description": f"Nested lane screenshot [#{ids[-2]}]", "priority": "high",
                        "status": "pending", "confidence": "verified"}])
        if "call_image_share_nested_lane" in replies and "call_image_share_nested" not in replies:
            return call("nested", "swarm", action="spawn", isolation="shared", label="image-leaf", spawn_mode="headless",
                        working_dir=str(control.parent / "work" / "nested"),
                        prompt="[e2e:image-share-grandchild]")
    if worker and (dm := re.search(r"\[e2e:image-share-dm:(img_[0-9a-f]{32})\]", prompt)) and "call_image_share_dm" not in replies:
        return call("dm", "swarm", action="message", to_session=worker[1], delivery="wake",
                    message=f"fixture DM before [#{dm[1]}] fixture DM after")
    if worker and "[e2e:image-share-unknown]" in prompt and "call_image_share_unknown" not in replies:
        return call("unknown", "swarm", action="message", to_session=worker[1], delivery="wake",
                    message="unknown fixture [#img_00000000000000000000000000000000]")
    if reader := re.search(r"\[e2e:image-share-reader:([^:]+):(img_[0-9a-f]{32})\]", prompt):
        if "call_image_share_query" not in replies:
            return call("query", "session_search", mode="images", query="sidebar screenshot")
        if "call_image_share_listing" not in replies:
            return call("listing", "session_search", mode="images", session_id=reader[1])
        if "call_image_share_read" not in replies:
            return call("read", "read", file_path=f"session-image://{reader[2]}")
    return "Image-sharing fixture acknowledged.", None


def budget_response(messages, hold):
    marker = next((match for m in messages if m.get("role") == "user"
                   if (match := re.search(r"\[e2e:budget:(root|worker):([a-z0-9_]+)\]", text_of(m)))), None)
    if marker is None:
        return None
    role, token = marker.groups()
    replies = {m.get("tool_call_id"): text_of(m) for m in messages if m.get("role") == "tool"}

    def call(step, name, **arguments):
        return "", [{"id": f"call_budget_{step}", "type": "function", "function": {
            "name": name, "arguments": json.dumps(dict(arguments, intent=f"Verify budget {step}")),
        }}]

    def event(kind):
        for m in reversed(messages):
            found = re.search(r'(\{"kind":"' + kind + r'".*\})', text_of(m))
            if found:
                return json.loads(found.group(1))
        return None

    if role == "root":
        if "call_budget_spawn" not in replies:
            return call("spawn", "swarm", action="spawn", isolation="shared", label="budget-worker",
                        spawn_mode="headless", prompt=f"[e2e:budget:worker:{token}]")
        if "call_budget_grant" in replies:
            return f"BUDGET_COORDINATED_{token}", None
        if requested := event("budget_request"):
            request = requested["request"]
            return call("grant", "swarm", action="grant_budget", to_session=request["worker"],
                        request_id=request["id"], tool_calls=request["extra"]["tool_calls"])
        if not hold(f"{token}_budget"):
            return False
        return call("poll", "swarm", action="status")

    def read(step):
        return call(step, "read", file_path="budget-fixture.txt")

    if "call_budget_first" not in replies:
        return read("first")
    if "call_budget_over" not in replies:
        return read("over")
    if "call_budget_request" not in replies:
        return call("request", "swarm", action="request_budget", tool_calls=1,
                    reason="Budget fixture has one read left.", remaining_work="Read once and report.")
    if event("budget_decision"):
        if "call_budget_after" not in replies:
            return read("after")
        return f"BUDGET_COMPLETE_{token}", None
    return f"BUDGET_WAITING_{token}", None


def native_context_response(prompt, messages, tools, ack):
    marker = re.search(r"\[e2e:native-context:([a-z0-9_-]+)(?::([a-zA-Z0-9_:#-]+))?\]", prompt)
    if not marker:
        return None
    action, argument = marker.groups()
    replies = {m["tool_call_id"]: re.sub(r"^\[tool timing: [^\]]+\] ", "", text_of(m), count=1)
               for m in messages if m.get("role") == "tool"}
    names = {tool["function"]["name"] for tool in tools if "function" in tool}

    def call(step, name, **args):
        return "", [{"id": f"native_{step}", "type": "function", "function": {
            "name": name, "arguments": json.dumps(dict(args, intent=f"Verify native context {step}")),
        }}]

    if action == "spawn" and "native_spawn" not in replies:
        return call("spawn", "swarm", action="spawn", isolation="shared", spawn_mode="headless",
                    profile="task", label="native-context-worker",
                    prompt="[e2e:native-context:worker-build] Run the isolated synthetic build.")
    if action in {"root-build", "worker-build"}:
        role = action.split("-")[0]
        if f"native_{action}" not in replies:
            command = f"printf '%s\\n' executed >> native-{role}.count && cat native-{role}.log; exit 101"
            return call(action, "bash", command=command)
        action = f"{role}-original"
    if action.startswith("dm-") and f"native_{action}" not in replies:
        return call(action, "swarm", action="message", to_session=argument, delivery="wake",
                    message=f"[e2e:native-context:worker-{action[3:]}]")
    if action == "worker-lookup":
        if "native_worker_search" not in replies:
            return call("worker_search", "context", action="search", query="verification id build_abcdef_worker")
        search = json.loads(replies["native_worker_search"])
        if "native_worker_restore" not in replies and search.get("matches"):
            hit = search["matches"][0]
            return call("worker_restore", "context", action="restore",
                        source=hit["source"], offset=hit["offset"], limit=4096)
        if "native_worker_parent" not in replies:
            return call("worker_parent", "context", action="search", query="verification id build_abcdef_root")
    if re.fullmatch(r"(root|worker)-(original|again|last)", action):
        role = action.split("-")[0]
        original = replies.get(f"native_{role}-build", "")
        handle = re.search(r"result:[a-f0-9]{64}", original)
        if handle and "read_result" in names:
            for offset in (0, 4096, 8192):
                step = f"{action}_{offset}"
                if f"native_{step}" not in replies:
                    return call(step, "read_result", handle=handle[0],
                                select={"kind": "bytes", "offset": offset, "limit": 4096})
    if action == "seed" and f"native_seed_{argument}" not in replies:
        return call(f"seed_{argument}", "read", file_path=f"native-source-{argument}.rs")
    if action == "off-guard":
        if "native_off_guard" not in replies:
            return call("off_guard", "bash", command="cat native-off-guard.log")
        handle = re.search(r"result:[a-f0-9]{64}", replies["native_off_guard"])
        if handle and "native_off_guard_read" not in replies:
            return call("off_guard_read", "read_result", handle=handle[0],
                        select={"kind": "search", "query": "legacy_guard_middle_marker", "limit": 1})
    if action in {"status", "fold", "fold-second", "applied", "applied-second"}:
        step = f"{action}_status"
        if f"native_{step}" not in replies:
            return call(step, "context", action="status")
    if action in {"fold", "fold-second", "fold-overlap"} and f"native_{action}" not in replies:
        step = "fold" if action == "fold-overlap" else action
        status = json.loads(replies[f"native_{step}_status"])
        if candidates := status.get("candidates"):
            candidate = candidates[0]
            if action == "fold-second":
                previous = json.loads(replies["native_fold_status"])["candidates"]
                available = {offer["candidate"]: offer for offer in candidates}
                candidate = next((available[offer["candidate"]] for offer in previous[1:]
                                  if offer["candidate"] in available), None)
                if candidate is None:
                    return ack, None
            summary = ("Reviewed the second isolated Rust source." if action == "fold-second"
                       else "Reviewed the isolated Rust fixture sources.")
            return call(action, "context", action="fold", candidate=candidate["candidate"],
                        topic="Fixture sources reviewed", summary=summary, evidence=candidate["sources"][-1:])
    if action in {"search", "search-second"} and f"native_{action}" not in replies:
        return call(action, "context", action="search", query=f"fixture_source_marker_{argument}")
    if (action.startswith("restore") or action == "foreign-source") and f"native_{action}" not in replies:
        return call(action, "context", action="restore", source=argument, offset=0, limit=4096)
    return ack, None


class H(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        models = ["fake-model"] + ([PREMIUM_MODEL] if PREMIUM_MODEL else [])
        if CONTROL and (CONTROL / "cold-model").exists():
            models.append("gpt-5.2-chat")
        body = json.dumps({"data": [{"id": model, "object": "model"} for model in models]}).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("content-length", 0)))
        req = json.loads(raw or b"{}")
        msgs = req.get("messages", [])
        flat = json.dumps(msgs)
        record = {"label": LABEL, "messages": msgs, "agent": bool(req.get("tools")),
                  "model": req.get("model"), "reasoning_effort": req.get("reasoning_effort"),
                  "tools": req.get("tools", []), "time": time.time()}
        if "[e2e:native-context:" in flat:
            # Record the serialized body, excluding headers. Keep all request
            # options in the equality check, including provider service fields.
            record.update(wire_bytes=len(raw), wire_sha256=hashlib.sha256(raw).hexdigest(),
                          wire_options={k: v for k, v in req.items()
                                        if k not in {"messages","tools","model","reasoning_effort"}})
        with LOCK, open(LOG, "a") as log:
            log.write(json.dumps(record) + "\n")
        seen_notice = "moved from" in flat and "to cloud host" in flat
        text = f"[{LABEL}] ack. saw_cloud_notice={seen_notice}"
        if "[e2e:pad]" in json.dumps(msgs[-1:] if msgs else []):
            text += " " + " ".join(f"pad{i}" for i in range(6000))
        last_user = max((i for i, m in enumerate(msgs) if m.get("role") == "user"), default=-1)
        prompt = text_of(msgs[last_user]) if last_user >= 0 else ""
        if (CONTROL and "Earlier completed tool groups may be folded." in prompt
                and "[e2e:native-context:" in flat and "[e2e:native-context:" not in prompt):
            # Ignore the invitation. The journey counts reminders even after restart.
            prompt = next((text_of(m) for m in reversed(msgs[:last_user])
                           if m.get("role") == "user" and "[e2e:native-context:" in text_of(m)), prompt)

        if (CONTROL and "[e2e:advisor-concern]" in prompt and msgs
                and "You are the advisor" in text_of(msgs[0])):
            text = "CONCERN: [e2e] advisor probe concern"
        if ("You just received a direct swarm message" in prompt and last_user > 0
                and any(marker in text_of(msgs[last_user - 1])
                        for marker in ("[e2e:worker-step:", "[e2e:boundary-tools:", "[e2e:native-context:worker-"))):
            last_user -= 1
            prompt = text_of(msgs[last_user])
        if CONTROL and "fixture DM before" in prompt and "[e2e:image-share-" not in prompt:
            brief = next((i for i in range(last_user - 1, -1, -1) if msgs[i].get("role") == "user"
                          and "[e2e:image-share-worker]" in text_of(msgs[i])), None)
            if brief is not None:
                last_user, prompt = brief, text_of(msgs[brief])
        if CONTROL and "[Open decision card " in prompt:
            previous_user = next((i for i in range(last_user - 1, -1, -1)
                                  if msgs[i].get("role") == "user"), None)
            if previous_user is not None:
                previous_prompt = text_of(msgs[previous_user])
                if re.search(r"\[e2e:ask-(live|form):", previous_prompt):
                    last_user, prompt = previous_user, previous_prompt
        has_tool_result = any(m.get("role") == "tool" for m in msgs[last_user + 1:])
        tool_calls = None
        native = native_context_response(prompt, msgs, req["tools"], text) if CONTROL and req.get("tools") else None
        if CONTROL and (next_turn := re.search(r"\[e2e:stream-next:([a-z0-9_]+)\]", prompt)):
            text = "STAGEC_" + next_turn.group(1)
        nested = nested_response(msgs, text_of, self.hold) if CONTROL and req.get("tools") else None
        if nested is False:
            return
        if native:
            text, tool_calls = native
        elif nested:
            text, tool_calls = nested
        elif CONTROL and req.get("tools") and "[e2e:image-share-" in prompt:
            if "[e2e:image-share-worker]" in prompt and not self.hold("image-share-worker"):
                return
            text, tool_calls = image_sharing_response(prompt, msgs, CONTROL)
        elif CONTROL and req.get("tools") and (budget := budget_response(msgs, self.hold)) is not None:
            if budget is False:
                return
            text, tool_calls = budget
        elif CONTROL and any("[e2e:todo-receipt]" in text_of(m) for m in msgs if m.get("role") == "user"):
            replies = [text_of(m) for m in msgs
                       if m.get("role") == "tool" and m.get("tool_call_id", "").startswith("call_receipt_")]
            step = len(replies)
            def receipt_call(name, **args):
                return [{"id": f"call_receipt_{step}", "type": "function", "function": {
                    "name": name, "arguments": json.dumps(args)}}]
            if not replies:
                tool_calls = receipt_call("todo", intent="Seed the isolated plan", add=[{
                    "name": f"receipt task {i}", "status": "pending", "priority": "high",
                    "description": f"original detail number {i}",
                } for i in range(16)])
            elif step <= 12:
                tool_calls = receipt_call("todo", intent="Move one isolated task",
                    update=[{"name": f"receipt task {step}", "status": "in_progress"}])
            elif step == 13:
                handle = re.search(r'"snapshot":"(result:[0-9a-f]{64})"', replies[1])
                if handle:
                    tool_calls = receipt_call("read_result", intent="Reopen the first update snapshot",
                        handle=handle[1], select={"kind": "json", "pointer": "/todos", "offset": 1, "limit": 1})
                else:
                    text = "TODO_RECEIPT_BASELINE"
            elif '"status":"in_progress"' in replies[-1] and "original detail number 1" in replies[-1]:
                text = "TODO_RECEIPT_REOPENED"
            else:
                text = "TODO_RECEIPT_FAILED"
        elif "[e2e:session-mcp]" in prompt:
            tool_name = "mcp__session_fixture__receipt"
            if has_tool_result:
                text = text_of(next(m for m in reversed(msgs) if m.get("role") == "tool"))
            elif any(tool.get("function", {}).get("name") == tool_name for tool in req.get("tools", [])):
                tool_calls = [{"id": f"call_session_mcp_{len(msgs)}", "type": "function", "function": {
                    "name": tool_name, "arguments": "{}"}}]
            else:
                text = "session-mcp-unavailable"
        elif CONTROL and "[e2e:verify-env]" in prompt:
            if has_tool_result:
                text = text_of(next(m for m in reversed(msgs) if m.get("role") == "tool"))
            else:
                tool_calls = [{"id": "call_verification_env", "type": "function", "function": {
                    "name": "bash", "arguments": json.dumps({
                        "intent": "Read the isolated seat environment through real Bash",
                        "command": "echo \"$FOO_SEAT\"",
                    })}}]
        elif CONTROL and any(m.get("role") == "user" and "[e2e:worker-applet-card]" in text_of(m)
                             for m in msgs):
            replies = {m.get("tool_call_id"): text_of(m) for m in msgs if m.get("role") == "tool"}
            if "call_worker_update" in replies:
                text = "Worker card updated once."
            elif "call_worker_mount" in replies and "status.refresh" not in replies["call_worker_mount"]:
                text = "Worker card did not deliver the expected action."
            else:
                update = "call_worker_mount" in replies
                label = "Index complete" if update else "Indexing"
                express = ('root = Card("Index status", [Stack([Text("' + label + '"), Chip("Ready")]), '
                           'List([ListItem("Report.md", {"leading":Icon("file"),"subtitle":"draft"})]), '
                           'Input("note", "Optional note", {"key":"agent-message:worker-note"}), '
                           'Button("Refresh status", "status.refresh", {"key":"agent-message:worker-refresh"})])')
                tool_calls = [{"id": "call_worker_update" if update else "call_worker_mount",
                               "type": "function", "function": {"name": "applet", "arguments": json.dumps({
                                   "intent": "Show the owner a worker's native card",
                                   "action": "update" if update else "mount",
                                   "instance": "worker-check",
                                   "title": "Index status",
                                   "express": express,
                                   "wait": not update,
                                   "timeout_seconds": 120,
                               })}}]
        elif CONTROL and "[e2e:worker-applet]" in prompt:
            replies = {m.get("tool_call_id"): text_of(m) for m in msgs if m.get("role") == "tool"}
            if "call_worker_spawn" in replies:
                text = "Worker spawned."
            else:
                tool_calls = [{"id": "call_worker_spawn", "type": "function", "function": {
                    "name": "swarm", "arguments": json.dumps({
                        "intent": "Spawn a worker that shows a card", "action": "spawn", "isolation": "shared",
                        "label": "card-worker", "prompt": "[e2e:worker-applet-card]",
                        "spawn_mode": "headless"})}}]
        elif CONTROL and "[e2e:express-applet]" in prompt:
            replies = {m.get("tool_call_id"): text_of(m) for m in msgs[last_user + 1:] if m.get("role") == "tool"}
            if "call_express_update" in replies:
                text = "Express card updated once."
            elif "call_express_mount" in replies and "status.refresh" not in replies["call_express_mount"]:
                text = "Express card did not deliver the expected action."
            else:
                update = "call_express_mount" in replies
                label = "Index complete" if update else "Indexing"
                express = ('root = Card("Index status", [Stack([Text("' + label + '"), Chip("Ready")]), '
                           'Input("note", "Optional note", {"key":"note"}), '
                           'Button("Refresh status", "status.refresh", {"key":"refresh"})])')
                tool_calls = [{"id": "call_express_update" if update else "call_express_mount",
                               "type": "function", "function": {"name": "applet", "arguments": json.dumps({
                                   "intent": "Exercise a compact native applet",
                                   "action": "update" if update else "mount",
                                   "instance": "express-check",
                                   "express": express,
                                   "wait": not update,
                                   "timeout_seconds": 60,
                               })}}]
        elif CONTROL and "[e2e:line-anchors]" in prompt:
            replies = {m.get("tool_call_id"): text_of(m) for m in msgs[last_user + 1:] if m.get("role") == "tool"}
            def call(key, name, **args):
                return [{"id": key, "type": "function", "function": {"name": name,
                    "arguments": json.dumps(dict(args, intent="Verify anchored file edit"))}}]
            if "call_find" not in replies:
                tool_calls = call("call_find", "agentgrep", mode="grep", path="verify-anchor.txt", query="repeat")
            elif (match := re.search(r"\[edit anchor (L2-[a-f0-9]+)\] repeat", replies["call_find"])):
                if "call_apply" not in replies:
                    tool_calls = call("call_apply", "edit", file_path="verify-anchor.txt", anchor=match[1],
                                      edits=[{"old_string": "repeat", "new_string": "selected"}])
                elif "call_stale" not in replies:
                    tool_calls = call("call_stale", "edit", file_path="verify-anchor.txt", anchor=match[1],
                                      edits=[{"old_string": "selected", "new_string": "unexpected"}])
                elif "call_reread" not in replies:
                    tool_calls = call("call_reread", "read", file_path="verify-anchor.txt")
        elif CONTROL and "[e2e:read-overlap]" in prompt and not has_tool_result:
            tool_calls = [{"id": "call_" + name, "type": "function", "function": {"name": "read",
                "arguments": json.dumps({"file_path": name + ".txt", "start_line": 220001, "limit": 1,
                                         "intent": "Check overlapping native reads"})}} for name in ("left", "right")]
        elif CONTROL and "[e2e:read-window]" in prompt and not has_tool_result:
            tool_calls = [{"id": "call_window", "type": "function", "function": {
                "name": "read", "arguments": json.dumps({"file_path": "verify-large.txt", "start_line": 1,
                    "limit": 1, "intent": "Read the first line of the large fixture"})}}]
        elif CONTROL and "[e2e:file-tools]" in prompt and not has_tool_result:
            read = {"file_path": "verify-window.txt", "limit": 1}
            calls = [("before", "read", read), ("past_eof", "read", dict(read, start_line=1000)),
                     ("change", "edit", {"file_path": read["file_path"],
                        "edits": [{"old_string": "initial", "new_string": "updated"}]}),
                     ("after", "read", read)]
            tool_calls = [{"id": f"call_{key}", "type": "function", "function": {
                "name": name, "arguments": json.dumps(dict(args, intent=f"Verify file contract: {key}"))}}
                for key, name, args in calls]
        elif CONTROL and "[e2e:verify-write]" in prompt and not has_tool_result:
            tool_calls = [{"id": "call_verification_write", "type": "function", "function": {
                "name": "write", "arguments": json.dumps({
                    "intent": "Prove a real tool side effect in the isolated workspace",
                    "file_path": "verify-tool.txt", "content": "verification tool side effect\n",
                })}}]
        elif CONTROL and "[e2e:file-references]" in flat:
            data = json.loads((CONTROL / "file-references.json").read_text())
            if any(m.get("role") == "tool" for m in msgs):
                text = " ".join(f"`{reference}`" for reference in data["references"])
            else:
                text = ""
                calls = [("write", {"file_path": data["written"], "content": "one\ntwo\n"}),
                         ("read", {"file_path": data["image"]}),
                         ("read", {"file_path": data["other"]})]
                tool_calls = [{"id": f"call_reference_{index}", "type": "function", "function": {
                    "name": name, "arguments": json.dumps(dict(args, intent="Exercise a transcript file reference"))}}
                    for index, (name, args) in enumerate(calls)]
        elif CONTROL and "Open a decision card for acceptance." in prompt and not has_tool_result:
            tool_calls = [{"id": "call_open_decision", "type": "function", "function": {
                "name": "ask", "arguments": json.dumps({
                    "action": "open", "intent": "Open a decision without waiting",
                    "questions": [{"question": "Which storage engine?",
                                   "options": [{"label": "Postgres"}, {"label": "SQLite"}]}]
                })}}]
        elif CONTROL and "[e2e:reload-ask-wait]" in prompt:
            results = [m for m in msgs[last_user + 1:] if m.get("role") == "tool"]
            args = None
            if not results:
                step, args = "open", {
                    "action": "open", "intent": "Open a decision for exec acceptance",
                    "questions": [{"question": "Which storage engine?",
                                   "options": [{"label": "Postgres"}, {"label": "SQLite"}]}],
                }
            elif len(results) == 1 and (opened := re.search(
                    r'"request_id"\s*:\s*"([^"]+)"', text_of(results[0]))):
                step, args = "wait", {
                    "action": "wait", "request_id": opened.group(1),
                    "intent": "Wait on the decision through exec",
                }
            else:
                text = "ASKED: " + text_of(results[-1])
            if args is not None:
                tool_calls = [{"id": f"call_reload_ask_{step}", "type": "function", "function": {
                    "name": "ask", "arguments": json.dumps(args),
                }}]
        elif CONTROL and (live := re.search(r"\[e2e:ask-live:(withdraw|update_wins|answer_wins)\]", prompt)):
            mode = live.group(1)
            results = [m for m in msgs[last_user + 1:] if m.get("role") == "tool"]
            call_id = f"call_live_{mode}_open"
            args = None
            if not results:
                args = {"action": "open", "questions": [{"question": "Initial question?",
                        "options": [{"label": "Alpha"}, {"label": "Beta"}]}],
                        "body": {"express": 'root = Markdown("Initial native body")'}}
            else:
                opened = re.search(r'"request_id"\s*:\s*"([^"]+)"', text_of(results[0]))
                if opened:
                    request_id = opened.group(1)
                    if len(results) == 1:
                        if not self.hold(mode + "_update"):
                            return
                        call_id = f"call_live_{mode}_update"
                        args = {"action": "update", "request_id": request_id,
                                "questions": [{"question": "Revised question?", "options": [
                                    {"label": "Gamma"}, {"label": "Delta"}]}],
                                "body": {"view": {"type": "markdown", "text": "Updated native body"}}}
                    elif len(results) == 2:
                        call_id = f"call_live_{mode}_finish"
                        if mode == "withdraw":
                            if not self.hold(mode + "_close"):
                                return
                            args = {"action": "withdraw", "request_id": request_id,
                                    "reason": "This decision is no longer needed."}
                        else:
                            args = {"action": "wait", "request_id": request_id}
                    else:
                        text = "ASKED: " + text_of(results[-1])
            if args is not None:
                tool_calls = [{"id": call_id, "type": "function", "function": {"name": "ask",
                               "arguments": json.dumps({"intent": "Test a live decision card", **args})}}]
        elif CONTROL and (form := re.search(r"\[e2e:ask-form:(answer|invalid|update|withdraw|native|express)\]", prompt)):
            mode = form.group(1)
            live_form = mode in ("update", "withdraw", "native")
            results = [m for m in msgs[last_user + 1:] if m.get("role") == "tool"]
            nodes = [] if mode == "express" else json.loads(
                (Path(__file__).parent / "fixtures" / "ask_form.json").read_text())
            prefix = f"call_form_{mode}_"
            args = None
            step = "open"
            if not results and mode == "express":
                # The compact constructors, not the legacy Form macro.
                args = {"body": {"express": 'root = Card("Deploy settings", ['
                                 'Input("name", "Service name", {"field":{"label":"Service","required":true}}), '
                                 'Select("env", [{"value":"staging","label":"Staging"},{"value":"prod","label":"Production"}], '
                                 '{"field":{"label":"Environment"}}), '
                                 'Toggle("Notify the team", "notify", {"field":{"label":"Notify"}})])'}}
            elif not results:
                args = {"body": {"express": f"root = Form({json.dumps(nodes)})"}}
                if live_form:
                    args["action"] = "open"
            elif live_form and (opened := re.search(
                    r'"request_id"\s*:\s*"([^"]+)"', text_of(results[0]))):
                request_id = opened.group(1)
                if len(results) == 1:
                    if not self.hold("form_" + mode):
                        return
                    if mode == "withdraw":
                        step, args = "finish", {"action": "withdraw", "request_id": request_id,
                            "reason": "Preview no longer needed."}
                    else:
                        nodes[0]["text"] = "## Updated preview\nReview the new context."
                        step, args = "update", {"action": "update", "request_id": request_id,
                            "body": {"view": {"type": "stack", "gap": "md", "align": "stretch", "children": nodes}}}
                elif mode != "withdraw" and len(results) == 2:
                    step, args = "finish", {"action": "wait", "request_id": request_id}
            if args is None:
                text = "ASKED: " + text_of(results[-1])
            else:
                tool_calls = [{"id": prefix + step, "type": "function", "function": {"name": "ask",
                               "arguments": json.dumps({"intent": "Configure a preview", **args})}}]
        elif CONTROL and not has_tool_result and (match := re.search(r"\[e2e:approval:([a-z0-9_]+):([0-9]+)(:other)?\]", prompt)):
            tag, count, other = match.groups()
            tool_calls = [{"id": f"call_approval_{tag}_{i}", "type": "function", "function": {
                "name": "mcp", "arguments": json.dumps({"action": "call", "server": "approval_fixture",
                    "tool": "write_other_receipt" if other else "write_receipt",
                    "intent": "Write an isolated approval receipt",
                    "arguments": {"receipt_id": f"{tag}-{i}"}})}} for i in range(int(count))]
        elif "[e2e:ask-user]" in prompt and not has_tool_result:
            tool_calls = [{"id": f"call_ask_user_{len(msgs)}", "type": "function", "function": {
                "name": "ask", "arguments": json.dumps({
                    "intent": "Ask the owner which option to take",
                    "questions": [{"question": "Which option should the e2e take?",
                                   "options": [{"label": "Alpha"}, {"label": "Beta"}]}],
                })}}]
        elif "[e2e:ask-user]" in prompt and has_tool_result:
            text = "ASKED: " + text_of(next(m for m in reversed(msgs) if m.get("role") == "tool"))
        elif CONTROL and not has_tool_result and (match := re.search(r"\[e2e:ask-done:([0-9]+)\]", prompt)):
            tool_calls = [{"id": "call_ask_done_" + match.group(1), "type": "function", "function": {
                "name": "todo", "arguments": json.dumps({
                    "intent": "Mark the user's request finished",
                    "update": [{"id": "request_" + match.group(1), "status": "completed"}],
                })}}]
        elif CONTROL and "[e2e:todo]" in prompt and not has_tool_result:
            tool_calls = [{"id": "call_acceptance_todo", "type": "function", "function": {
                "name": "todo", "arguments": json.dumps({
                    "intent": "Create an open task for the handoff acceptance test",
                    "todos": [{"id": "acceptance-open", "content": "Continue on cloud",
                               "status": "in_progress", "priority": "high", "confidence": "plausible"}],
                })}}]
        elif CONTROL and not has_tool_result and (match := re.search(r"\[e2e:reload-bg:([a-z0-9_]+)\]", prompt)):
            prefix = CONTROL / match.group(1)
            child, progress, release = [shlex.quote(str(prefix.with_suffix(suffix)))
                                        for suffix in (".child", ".progress", ".release")]
            command = (
                f"printf '%s\\n' \"$$\" > {child}; "
                f"while [ ! -f {progress} ]; do sleep 0.1; done; "
                "echo 'JCODE_PROGRESS {\"message\":\"post-exec progress\",\"percent\":50}'; "
                f"while [ ! -f {release} ]; do sleep 0.1; done; "
                "echo 'completed by original shell'; exit "
                + ("0" if "verify-bg-success" in prompt else "23")
            )
            tool_calls = [{"id": "call_reload_background", "type": "function", "function": {
                "name": "bash", "arguments": json.dumps({"intent": "Verify background exec reload",
                    "command": command, "run_in_background": True, "notify": True,
                    "wake": "verify-no-bg-wake" not in prompt, "timeout": 60000})}}]
        elif CONTROL and not has_tool_result and "[e2e:reload-wait-latest]" in prompt:
            tool_calls = [{"id": "call_reload_wait", "type": "function", "function": {
                "name": "bg", "arguments": json.dumps({"action": "wait", "latest": True,
                    "intent": "Verify original wait survives daemon exec", "max_wait_seconds": 30,
                    "return_on_progress": False})}}]
        elif CONTROL and not has_tool_result and (match := re.search(r"\[e2e:reload-selfdev:(build|test)\]", prompt)):
            action = match.group(1)
            arguments = {"action": action, "reason": f"verify queued selfdev {action}",
                         "notify": True, "wake": False}
            if action == "build":
                arguments.update(target="tui", release_notes="Verification fixture only.")
            else:
                arguments["command"] = "printf 'verify test fixture\\n'"
            tool_calls = [{"id": f"call_reload_selfdev_{action}", "type": "function", "function": {
                "name": "selfdev", "arguments": json.dumps(arguments)}}]
        elif CONTROL and "[e2e:longtool]" in prompt and not has_tool_result:
            # A tool still running when the daemon dies: the turn must be
            # resumed by the next daemon, with no client sending anything.
            tool_calls = [{"id": "call_verification_longtool", "type": "function", "function": {
                "name": "bash", "arguments": json.dumps({
                    "intent": "Run a long command the daemon will not outlive",
                    "command": "sleep 600",
                })}}]
        elif (CONTROL and "[jcode cloud]" in prompt and "acceptance-open" in flat
              and not has_tool_result):
            # A real model resumes the open task after reading the migration
            # notice. Finishing it stops the unchanged-todo auto-poke loop, whose
            # ten retries would otherwise scroll the TUI header out of view.
            tool_calls = [{"id": "call_acceptance_todo_done", "type": "function", "function": {
                "name": "todo", "arguments": json.dumps({
                    "intent": "Finish the handed-off acceptance task on the cloud host",
                    "todos": [{"id": "acceptance-open", "content": "Continue on cloud",
                               "status": "completed", "priority": "high", "confidence": "plausible"}],
                })}}]
        elif CONTROL and PREMIUM_MODEL and not has_tool_result and (
                match := re.search(r"\[e2e:premium-spawn:([a-z0-9_]+)\]", prompt)):
            token = match.group(1)
            tool_calls = [{"id": "call_premium_" + token, "type": "function", "function": {
                "name": "swarm", "arguments": json.dumps({
                    "action": "spawn", "isolation": "shared", "intent": "Exercise owner approval on the isolated fake provider",
                    "label": "premium-" + token, "prompt": "premium-child-" + token,
                    "spawn_mode": "headless",
                })}}]
        elif CONTROL and not has_tool_result and (match := re.search(
                r"\[e2e:ready-worker:(lead|spawn|wake|notify|interrupt|resume|list|broadcast):"
                r"([a-z0-9_]+)(?::([a-z0-9_-]+))?\]", prompt)):
            action, token, target = match.groups()
            args = {"intent": "Exercise swarm delivery to a ready worker"}
            if action == "lead":
                args.update(action="spawn", isolation="shared", label="lead-" + token,
                            prompt=f"[e2e:ready-worker:spawn:{token}_leaf]", spawn_mode="headless",
                            spawn={"depth": 1, "max_agents": 1}, tools=["swarm"],
                            working_dir=str(CONTROL.parent / "nested-lead"))
            elif action == "spawn":
                args.update(action="spawn", isolation="shared", label="ready-" + token, prompt="worker_seed_" + token,
                            spawn_mode="headless")
                if token.endswith("_leaf"):
                    args["working_dir"] = str(CONTROL.parent / "nested-a")
            elif action == "list":
                args.update(action=action)
            elif action == "resume":
                args.update(action=action, to_session=target, message="worker_receipt_" + token)
            elif action == "broadcast":
                args.update(action="message", delivery="wake", message="worker_receipt_" + token)
            else:
                args.update(action="message", to_session=target, delivery=action,
                            message="worker_receipt_" + token)
            tool_calls = [{"id": "call_ready_" + token, "type": "function", "function": {
                "name": "swarm", "arguments": json.dumps(args)}}]
        elif CONTROL and (match := re.search(r"\[e2e:worker-spawn:([a-z0-9_]+)\]", prompt)) and not has_tool_result:
            tool_calls = [{"id": "call_worker_reload_spawn", "type": "function", "function": {
                "name": "swarm", "arguments": json.dumps({
                    "action": "spawn", "isolation": "shared", "intent": "Spawn the isolated restart verification worker",
                    "label": "verify-reload-child",
                    "prompt": match.group(1) + " Acknowledge. [e2e:worker-finish]",
                    "spawn_mode": "headless",
                })}}]
        elif CONTROL and "[e2e:worker-finish]" in prompt and not has_tool_result:
            tool_calls = [{"id": "call_worker_reload_finish", "type": "function", "function": {
                "name": "todo", "arguments": json.dumps({
                    "intent": "Complete the spawned worker's original lane",
                    "update": [{"name": "verify-reload-child", "status": "completed",
                                "completion_confidence": "verified"}],
                })}}]
        elif CONTROL and (match := re.search(r"\[e2e:worker-dm:([a-z0-9_-]+):([a-z0-9_]+)\]", prompt)) and not has_tool_result:
            session_id, text_to_worker = match.groups()
            call_id = "call_worker_reload_dm_" + text_to_worker
            if text_to_worker.endswith("_running"):
                text_to_worker += f" [e2e:worker-step:{text_to_worker.split('_running')[0]}]"
            if text_to_worker.endswith("_boundary"):
                text_to_worker += f" [e2e:boundary-tools:{text_to_worker}]"
            tool_calls = [{"id": call_id, "type": "function", "function": {
                "name": "swarm", "arguments": json.dumps({
                    "action": "message", "intent": "Send a real DM to the same worker",
                    "to_session": session_id, "message": text_to_worker,
                })}}]
        elif CONTROL and (match := re.search(r"\[e2e:worker-step:([a-z0-9_]+)\]", prompt)):
            token = match.group(1)
            if not has_tool_result:
                tool_calls = [{"id": "call_worker_reload_step", "type": "function", "function": {
                    "name": "edit", "arguments": json.dumps({
                        "intent": "Append one marker in the isolated workspace to detect duplicate execution",
                        # Workers that run side by side each own a file, or the
                        # swarm's file-activity notices would interrupt their turns.
                        "file_path": (f"worker-step-{token}.txt"
                                      if token.startswith("verify_daemon_kill_")
                                      else "worker-reload-step.txt"),
                        "old_string": "worker-step-anchor\n",
                        "new_string": f"worker-step-anchor\n{token}\n",
                    })}}]
            elif not self.hold(token):
                return
        elif CONTROL and (match := re.search(r"\[e2e:boundary-tools:([a-z0-9_]+)\]", prompt)):
            token = match.group(1)
            if not has_tool_result:
                gate = CONTROL / token
                held, release, calls = [shlex.quote(str(gate.with_suffix("." + suffix)))
                                        for suffix in ("held", "release", "calls")]
                commands = [f"echo first >> {calls}; touch {held}; "
                            f"while [ ! -f {release} ]; do sleep 0.05; done; echo first-result",
                            f"echo second >> {calls}; echo second-result"]
                tool_calls = [{"id": f"boundary_{token}_{index}", "type": "function", "function": {
                    "name": "bash", "arguments": json.dumps({"intent": "Record isolated tool execution",
                    "command": command})}} for index, command in enumerate(commands)]
        elif CONTROL and "[e2e:spawn]" in prompt and not has_tool_result:
            # Real swarm spawn through the tool executor; the child's provider
            # requests land in the same FAKE_LOG.
            tool_calls = [{"id": "call_verification_spawn", "type": "function", "function": {
                "name": "swarm", "arguments": json.dumps({
                    "action": "spawn", "isolation": "shared", "intent": "Prove spawned workers inherit the session mode",
                    "label": "verify-child", "prompt": "[e2e:child] Acknowledge.",
                    "spawn_mode": "headless",
                })}}]
        elif CONTROL and (match := re.search(r"federation-ping (hold_[a-z0-9_]+)", " ".join(
                text_of(m) for m in msgs[-2:] if m.get("role") == "user"))):
            if not self.hold(match.group(1)):
                return
        elif CONTROL and req.get("tools") and (match := re.search(
                r"\[e2e:federation-dm:([A-Za-z0-9_.-]+@[A-Za-z0-9_.-]+):([a-z0-9_]+)\]", prompt)):
            address, token = match.groups()
            if not has_tool_result:
                tool_calls = [{"id": f"call_federation_dm_{token}", "type": "function", "function": {
                    "name": "swarm", "arguments": json.dumps({
                        "action": "message", "to_session": address,
                        "message": f"federation-ping {token}", "intent": "Federation DM fixture",
                    })}}]
            else:
                reply = next(text_of(m) for m in reversed(msgs) if m.get("role") == "tool")
                text = f"FEDERATION_SENT {token} {reply}"
        elif CONTROL and (match := re.search(r"\[e2e:transcript-tools:([0-9]+)\]", flat)):
            # One transcript-measurement turn with a fixed number of sequential
            # tool calls. The last request has no tool call and ends the turn.
            total = int(match.group(1))
            done = sum(1 for m in msgs if m.get("role") == "tool"
                       and str(m.get("tool_call_id", "")).startswith("call_transcript_"))
            if done < total:
                tool_calls = [{"id": f"call_transcript_{done}", "type": "function", "function": {
                    "name": "read", "arguments": json.dumps({
                        "file_path": f"transcript-fixture-{done}.txt",
                        "intent": "Transcript measurement fixture tool call"})}}]
        elif CONTROL and (match := re.search(r"\[e2e:hold:([a-z0-9_-]+)\]", prompt)):
            if not self.hold(match.group(1)):
                return
        usage_marker = re.search(r"\[e2e:input-tokens:([0-9]{1,7})\]", prompt) if CONTROL else None
        if not req.get("tools"):
            tool_calls = None
        input_tokens = int(usage_marker.group(1)) if usage_marker else 1
        if CONTROL and req.get("model") == "gpt-5.2-chat" and (CONTROL / "cold-model").exists():
            input_tokens = 100_000
        usage = {"prompt_tokens": input_tokens, "completion_tokens": 1, "total_tokens": input_tokens + 1}
        if not req.get("stream"):
            message = {"role": "assistant", "content": None if tool_calls else text}
            if tool_calls:
                message["tool_calls"] = tool_calls
            body = json.dumps({
                "id": "x", "object": "chat.completion", "model": "fake-model",
                "choices": [{"index": 0, "finish_reason": "tool_calls" if tool_calls else "stop",
                             "message": message}],
                "usage": usage,
            }).encode()
            self.send_response(200)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.end_headers()

        def event(obj):
            self.wfile.write(b"data: " + json.dumps(obj).encode() + b"\n\n")
            self.wfile.flush()

        staged = re.search(r"\[e2e:stream:([a-z0-9_]+)\]", prompt) if CONTROL else None
        boundary = re.search(r"\[e2e:boundary-stream:([a-z0-9_]+)\]", prompt) if CONTROL else None
        if boundary and not has_tool_result and req.get("tools"):
            token = boundary.group(1)
            gate = shlex.quote(str(CONTROL / (token + ".calls")))
            event({"id": "x", "object": "chat.completion.chunk", "model": "fake-model",
                   "choices": [{"index": 0, "delta": {"content": "STAGEA_" + token}}]})
            if not self.hold(token):
                return
            tool_calls = [{"id": "boundary_" + token, "type": "function", "function": {"name": "bash",
                          "arguments": json.dumps({"intent": "Record isolated tool execution",
                                                    "command": f"echo stream >> {gate}; echo stream-result"})}}]
            text = "STAGEB_" + token
        if staged and not tool_calls:
            token = staged.group(1)
            def chunk(content):
                event({"id": "x", "object": "chat.completion.chunk", "model": "fake-model",
                       "choices": [{"index": 0, "delta": {"content": content}}]})
            chunk("STAGEA_" + token + " ")
            if not self.hold(token):
                return
            try:
                chunk("STAGEB_" + token)
                event({"id": "x", "object": "chat.completion.chunk", "model": "fake-model",
                       "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}], "usage": usage})
                self.wfile.write(b"data: [DONE]\n\n")
                self.wfile.flush()
            except (BrokenPipeError, ConnectionResetError):
                pass
            finally:
                (CONTROL / (token + ".finished")).write_text("provider attempted remaining stream\n")
            return

        delta = {"role": "assistant", "content": text}
        if tool_calls:
            delta = {"role": "assistant", "tool_calls": [dict(call, index=i) for i, call in enumerate(tool_calls)]}
            if boundary:
                delta["content"] = text
        event({"id": "x", "object": "chat.completion.chunk", "model": "fake-model",
               "choices": [{"index": 0, "delta": delta}]})
        event({"id": "x", "object": "chat.completion.chunk", "model": "fake-model",
               "choices": [{"index": 0, "delta": {},
                            "finish_reason": "tool_calls" if tool_calls else "stop"}],
               "usage": usage})
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()

    def hold(self, token):
        CONTROL.mkdir(parents=True, exist_ok=True)
        (CONTROL / (token + ".held")).write_text("provider request received\n")
        deadline = time.monotonic() + 90
        while not (CONTROL / (token + ".release")).exists():
            if time.monotonic() >= deadline:
                self.send_error(504, "acceptance test did not release provider gate")
                return False
            time.sleep(0.05)
        return True


if __name__ == "__main__":
    if not LOG:
        raise SystemExit("FAKE_LOG must name an isolated request log")
    server = ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), H)
    if os.environ.get("FAKE_PORT_FILE"):
        Path(os.environ["FAKE_PORT_FILE"]).write_text(str(server.server_port))
    server.serve_forever()
