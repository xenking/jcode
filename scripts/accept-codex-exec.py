#!/usr/bin/env python3
"""Exercise native raw exec over a private Responses peer."""

import argparse
import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import runpy
import tempfile
import threading


RUN = runpy.run_path(str(Path(__file__).with_name("accept-mcp-typed.py")))["Run"]
MODEL = "gpt-5.3-codex"
SOURCE = 'text(ALL_TOOLS.some(x => x.name === "read_result"));\nreturn {ok: true, example: "éñ\\n\\\"x"};'
CALL = {"type": "custom_tool_call", "id": "ctc_run", "call_id": "call_run", "name": "exec", "input": SOURCE}


class Responses(BaseHTTPRequestHandler):
    advertised = []
    replay = []

    def log_message(self, *_):
        pass

    def do_GET(self):
        raw = json.dumps({"object": "list", "data": [{"id": MODEL, "object": "model"}]}).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def do_POST(self):
        req = json.loads(self.rfile.read(int(self.headers["content-length"])))
        replay = [item for item in req.get("input", []) if item.get("call_id") == CALL["call_id"]]
        if replay:
            type(self).replay = replay
            events = [{"type": "response.output_text.delta", "delta": "fixture-ok"}]
            output = []
        else:
            type(self).advertised = req["tools"]
            events = [{"type": "response.output_item.added", "output_index": 0, "item": {**CALL, "input": ""}}]
            for part in (SOURCE[:23], SOURCE[23:]):
                events.append({"type": "response.custom_tool_call_input.delta", "output_index": 0,
                               "item_id": CALL["id"], "delta": part})
            events.extend([
                {"type": "response.custom_tool_call_input.done", "output_index": 0,
                 "item_id": CALL["id"], "input": SOURCE},
                {"type": "response.output_item.done", "output_index": 0, "item": CALL},
            ])
            output = [CALL]
        response_id = "resp_after" if replay else "resp_before"
        events.insert(0, {"type": "response.created", "response": {"id": response_id}})
        events.append({"type": "response.completed", "response": {
            "id": response_id, "status": "completed", "output": output,
        }})
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.end_headers()
        for event in events:
            self.wfile.write(b"data: " + json.dumps(event).encode() + b"\n\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="codex-exec-") as home, ThreadingHTTPServer(("127.0.0.1", 0), Responses) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        run = RUN(args.binary.resolve(), Path(home), "r", {}, "")
        run.base = run.base[:3] + ["--provider", "openai", "--model", MODEL]
        run.env.update(JCODE_OPENAI_API_BASE=f"http://127.0.0.1:{server.server_port}/v1",
                       OPENAI_API_KEY="fixture-only", RUST_MIN_STACK="16777216")
        try:
            result = run.cli("--socket", run.sock, "run", "go")
            assert result.returncode == 0, (result.stdout, result.stderr)
            tools = {item.get("name"): item for item in Responses.advertised}
            assert "codemode" not in tools and tools["exec"]["type"] == "custom", tools.get("exec")
            assert tools["exec"]["format"] == {"type": "text"}, tools["exec"]
            call, output = Responses.replay
            assert call["type"] == "custom_tool_call" and call["input"] == SOURCE, call
            assert output["type"] == "custom_tool_call_output", output
            assert 'console:\ntrue' in output["output"] and '"ok": true' in output["output"], output
            print("Raw exec reached QuickJS and replayed the exact JS source with its matching output.")
        finally:
            run.stop()
            server.shutdown()


if __name__ == "__main__":
    main()
