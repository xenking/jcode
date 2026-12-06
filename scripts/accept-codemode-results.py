#!/usr/bin/env python3
"""Measure model-visible tool bytes and turns against a private jcode binary.

Usage: python3 scripts/accept-codemode-results.py /path/to/jcode [--baseline]
All provider and MCP traffic stays in this process or its local stdio peer.
"""
import argparse
import json
import os
import pathlib
import re
import runpy
import tempfile
import threading
import time
from http.server import ThreadingHTTPServer


SCRIPTS = pathlib.Path(__file__).resolve().parent
FIXTURES = SCRIPTS / "fixtures"
SHARED = runpy.run_path(str(SCRIPTS / "accept-mcp-typed.py"))
Run = SHARED["Run"]


def content(message):
    value = message["content"]
    if isinstance(value, list):
        return "\n".join(block.get("text", "") for block in value)
    return value or ""


def provider(step):
    class Handler(SHARED["Provider"]):
        outputs = []
        model_requests = 0
        model_calls = 0

        def do_POST(self):
            request = json.loads(self.rfile.read(int(self.headers["content-length"])))
            cls = type(self)
            cls.model_requests += 1
            messages = request.get("messages", [])
            last = messages[-1] if messages else {}
            if last.get("role") == "tool":
                cls.outputs.append(content(last))
            dispatch = step(cls.outputs) if request.get("tools") else None
            if dispatch is not None:
                name, args = dispatch
                cls.model_calls += 1
                call = {"index": 0, "id": f"fixture-{cls.model_calls}", "type": "function", "function": {
                    "name": name, "arguments": json.dumps({"intent": "run synthetic result fixture", **args})}}
                delta, reason = {"role": "assistant", "tool_calls": [call]}, "tool_calls"
            else:
                delta, reason = {"role": "assistant", "content": "fixture-ok"}, "stop"
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.end_headers()
            for choice in [{"index": 0, "delta": delta}, {"index": 0, "delta": {}, "finish_reason": reason}]:
                item = {"id": "fixture", "object": "chat.completion.chunk", "model": "fake-model", "choices": [choice]}
                self.wfile.write(b"data: " + json.dumps(item).encode() + b"\n\n")
            self.wfile.write(b"data: [DONE]\n\n")

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server, Handler


def trial(binary, root, name, planner):
    peer = {"fixture": {"command": "python3", "args": ["-I", "-u", str(FIXTURES / "codemode_result_mcp.py")],
                     "shared": False, "timeout_secs": 10}}
    Run.__init__.__globals__["start_provider"] = provider
    run = Run(binary, root, name, peer, planner)
    try:
        listing = run.cli("mcp", "test", "fixture")
        assert listing.returncode == 0 and "gitlab_api_get" in listing.stdout, (listing.stdout, listing.stderr)
        result = run.cli("--socket", run.sock, "run", "go")
        assert result.returncode == 0, (result.stdout, result.stderr)
        outputs = run.handler.outputs
        assert outputs, (result.stdout, result.stderr)
        nested = [re.findall(r"\[(\d+) tool calls?(?:,|\])", text) for text in outputs]
        print(json.dumps({"case": name, "result_bytes": [len(x.encode()) for x in outputs],
                          "model_requests": run.handler.model_requests,
                          "model_tool_calls": run.handler.model_calls,
                          "nested_calls": [int(n) for ns in nested for n in ns]}), flush=True)
        if name == "direct" and len(outputs) == 2:
            prove_cleanup(run)
        return outputs
    finally:
        run.stop()


def prove_cleanup(run):
    home = pathlib.Path(run.env["JCODE_HOME"])
    store = home / "session-tool-results"
    [session] = list(store.iterdir())
    [blob] = [path for path in session.iterdir() if path.is_file()]
    assert blob.stat().st_size > 600_000, blob.stat()
    snapshot = home / "sessions" / f"{session.name}.json"
    checkpoint = [snapshot, snapshot.with_suffix(".bak"), snapshot.with_suffix(".journal.jsonl")]
    for path in checkpoint:
        path.unlink(missing_ok=True)
    (home / "sessions-bak-prune.stamp").unlink(missing_ok=True)
    old = time.time() - 172800
    os.utime(session, (old, old))
    restart = run.cli("--socket", run.sock + "2", "run", "startup cleanup")
    assert restart.returncode == 0, (restart.stdout, restart.stderr)
    assert not session.exists(), list(store.iterdir())
    print("startup cleanup removed the orphaned result directory", flush=True)


def once(name, args):
    return lambda outputs: None if outputs else (name, args)


def direct_page(outputs):
    if not outputs:
        return "mcp", {"action": "call", "server": "fixture", "tool": "gitlab_api_get",
                       "arguments": {"path": "/api/v4/merge_requests?page=1"}}
    if len(outputs) == 1 and (match := re.search(r"result:[a-f0-9]{64}", outputs[0])):
        return "read_result", {"handle": match[0], "select": {"kind": "json", "pointer": "/data",
                               "offset": 98, "limit": 2, "fields": ["id", "title"]}}
    return None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=pathlib.Path)
    parser.add_argument("--baseline", action="store_true", help="measure the pre-fix behavior")
    args = parser.parse_args()
    refusal = """
const path = '/api/v4/merge_requests?reject=1&page=1';
try {
  const value = await tools.mcp__fixture__gitlab_api_get({path});
  return {oldType: typeof value};
} catch (e) {
  const page = await tools.mcp__fixture__gitlab_api_get({path, fields:['id','title']});
  return {kind:e.kind, page:e.data.next_page, count:page.data.length};
}
"""
    with tempfile.TemporaryDirectory(prefix="cm-results-") as temp:
        root = pathlib.Path(temp)
        owner = trial(args.binary, root, "owner", once("codemode", {"code": (FIXTURES / "codemode_owner.js").read_text()}))
        direct = trial(args.binary, root, "direct", direct_page)
        rejected = trial(args.binary, root, "rejected", once("codemode", {"code": refusal}))
        if args.baseline:
            assert '"total": 100' not in owner[0] and "[2 tool calls" in owner[0], owner[0]
            assert len(direct) == 1 and "result:" not in direct[0], direct[0][:400]
            assert '"oldType": "string"' in rejected[0], rejected[0]
        else:
            assert '"total": 100' in owner[0] and len(owner[0].encode()) < 1400, owner[0]
            assert len(direct) == 2 and "Result stored" in direct[0], direct[0][:400]
            page = re.sub(r"^\[tool timing: [^\]]*\]\s*", "", direct[1])
            assert json.loads(page)["items"] == [{"id": 98, "title": "🚀"}, {"id": 99, "title": "🚀"}], direct[1]
            assert '"kind": "mcp_tool_error"' in rejected[0] and '"count": 100' in rejected[0], rejected[0]


if __name__ == "__main__":
    main()
