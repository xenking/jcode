"""Capture the exact HTTP bodies received by the local synthetic provider."""
from contextlib import contextmanager
from hashlib import sha256
from http.server import ThreadingHTTPServer
import json
from threading import Thread

import trials
from runner import require


def packed(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode()


class Provider(trials.Fixture):
    def do_POST(self):
        if self.path != "/v1/chat/completions":
            return self.send_error(404)
        raw = self.rfile.read(int(self.headers["content-length"]))
        try:
            request = json.loads(raw)
            self.server.seen.append(dict(body=request, wire_bytes=len(raw), wire_sha256=sha256(raw).hexdigest()))
            reply = self.server.answer(request)
            delta = {"role": "assistant"}
            if isinstance(reply, list):
                delta["tool_calls"] = [
                    dict(index=index, id=call, type="function", function=dict(name=name, arguments=packed(args).decode()))
                    for index, (call, name, args) in enumerate(reply)
                ]
                reason = "tool_calls"
            else:
                delta["content"] = reply
                reason = "stop"
            def chunk(value, finish=None):
                return b"data: " + packed(dict(
                    id="wirelab", object="chat.completion.chunk", model=trials.MODEL,
                    choices=[dict(index=0, delta=value, finish_reason=finish)],
                )) + b"\n\n"
            self.reply(chunk(delta) + chunk({}, reason) + b"data: [DONE]\n\n", "text/event-stream")
        except (ValueError, KeyError, TypeError) as error:
            self.server.errors.append(str(error))
            self.send_error(422)


@contextmanager
def provider(env, answer):
    with ThreadingHTTPServer(("127.0.0.1", 0), Provider) as server:
        server.answer, server.seen, server.errors = answer, [], []
        thread = Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True)
        thread.start()
        try:
            yield {**env, "OPENAI_COMPAT_API_KEY": "wirelab-fixture",
                   "JCODE_OPENAI_COMPAT_DEFAULT_MODEL": trials.MODEL,
                   "JCODE_OPENAI_COMPAT_API_BASE": f"http://127.0.0.1:{server.server_port}/v1"}, server.seen
            require(not server.errors, f"loopback provider errors: {server.errors}")
        finally:
            server.shutdown()
            thread.join()


def result(request, call):
    rows = [m["content"] for m in request["messages"]
            if m["role"] == "tool" and m.get("tool_call_id") == call]
    require(len(rows) <= 1, f"duplicate wire result for {call}")
    return rows[0] if rows else None
