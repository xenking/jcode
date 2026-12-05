#!/usr/bin/env python3
"""Exercise image sharing over the real daemon and OpenAI-compatible wire."""

import base64
import hashlib
import json
import os
from pathlib import Path
import re
import socket
import struct
import subprocess
import sys
import tempfile
import time
import zlib


def png(rgb):
    def chunk(kind, body):
        return struct.pack(">I", len(body)) + kind + body + struct.pack(">I", zlib.crc32(kind + body))
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", 1, 1, 8, 2, 0, 0, 0)) + chunk(b"IDAT", zlib.compress(b"\0" + rgb)) + chunk(b"IEND", b"")


def wait_for(check, description, seconds=30):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        result = check()
        if result:
            return result
        time.sleep(0.1)
    raise AssertionError(f"timed out: {description}")


class Client:
    def __init__(self, sock, cwd, session_id=None):
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.settimeout(45)
        self.sock.connect(str(sock))
        self.reader = self.sock.makefile("rb")
        self.send(type="subscribe", id=1, working_dir=str(cwd), target_session_id=session_id,
                  continue_on_disconnect=True)
        self.session = self.until(lambda e: e.get("type") == "session")["session_id"]
        self.until(lambda e: e.get("type") == "done" and e.get("id") == 1)

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.reader.close()
        self.sock.close()

    def send(self, **event):
        self.sock.sendall(json.dumps(event).encode() + b"\n")

    def until(self, predicate, allow_admission_rejection=False):
        while line := self.reader.readline():
            event = json.loads(line)
            if event.get("type") == "error" and not (
                    allow_admission_rejection and event.get("message") == "Already processing a message"):
                raise AssertionError(event)
            if predicate(event):
                return event
        raise AssertionError("daemon disconnected")

    def turn(self, index, content, images=()):
        # A worker completion can wake the root just as its prior turn finishes.
        # Retry only a rejected admission, never a request the daemon accepted.
        for attempt in range(40):
            request_id = index * 100 + attempt
            self.send(type="message", id=request_id, content=content, images=images)
            event = self.until(lambda e: e.get("type") in ("done", "error") and e.get("id") == request_id,
                               allow_admission_rejection=True)
            if event.get("type") == "done":
                return event
            time.sleep(0.05)
        raise AssertionError("daemon never admitted the turn")


def observe(log, needle, role="user", call_id=None):
    def find():
        for line in log.read_text().splitlines():
            try:
                request = json.loads(line)
            except json.JSONDecodeError:
                continue  # the writer may still be appending the last line
            if not request["agent"]:
                continue
            for message in request["messages"]:
                if (message["role"] == role and needle in json.dumps(message["content"])
                        and (call_id is None or message.get("tool_call_id") == call_id)):
                    return message["content"]
        return None
    return wait_for(find, needle)


def requests(log):
    for line in log.read_text().splitlines():
        try:
            yield json.loads(line)
        except json.JSONDecodeError:
            continue  # the writer may still be appending the last line


def worker_dm_requests(log):
    """Worker requests carrying the image DM, with the DM's message indexes."""
    for request in requests(log):
        users = [(i, m) for i, m in enumerate(request["messages"]) if m["role"] == "user"]
        if any("[e2e:image-share-worker]" in json.dumps(m["content"]) for _, m in users):
            copies = [i for i, m in users if "fixture DM before" in json.dumps(m["content"])]
            if copies:
                yield request, copies


def image_part(part):
    url = part["image_url"]
    url = url if isinstance(url, str) else url["url"]
    prefix, data = url.split(",", 1)
    assert prefix == "data:image/png;base64", prefix
    return hashlib.sha256(base64.b64decode(data)).hexdigest()


def proof(binary, evidence, root):
    home, jcode, tmp, control, work = [root / name for name in ("home", "jc", "tmp", "ctl", "work")]
    for folder in (home, jcode, tmp, control, work, work / "worker", work / "nested"):
        folder.mkdir(mode=0o700)
    (jcode / "config.toml").write_text(
        '[agents.nesting]\ndefault_depth = 2\n'
        '[agents.nesting.level.1]\nmodels = ["openai-compatible:fake-model"]\n')
    sock, log = root / "daemon.sock", root / "requests.jsonl"
    common = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "HOME": str(home),
              "TMPDIR": str(tmp), "JCODE_HOME": str(jcode), "JCODE_TEST_SESSION": "1",
              "JCODE_RUNTIME_DIR": str(tmp), "XDG_RUNTIME_DIR": str(tmp), "JCODE_SOCKET": str(sock),
              "JCODE_NO_AUTO_UPDATE": "1", "JCODE_NO_TELEMETRY": "1", "JCODE_TELEMETRY": "off"}
    fake = Path(__file__).with_name("fake_openai_server.py")
    port_file = control / "port"
    with subprocess.Popen([sys.executable, str(fake), "0"], env={**common, "FAKE_LOG": str(log),
                          "FAKE_CONTROL_DIR": str(control), "FAKE_PORT_FILE": str(port_file)}) as provider:
        port = int(wait_for(lambda: port_file.exists() and port_file.read_text(), "fake provider port"))
        env = {**common, "JCODE_OPENAI_COMPAT_API_BASE": f"http://127.0.0.1:{port}/v1",
               "OPENAI_COMPAT_API_KEY": "fixture-only", "JCODE_OPENAI_COMPAT_DEFAULT_MODEL": "fake-model"}
        base = [str(binary.resolve()), "--no-update", "--no-selfdev", "--provider", "openai-compatible",
                "--model", "fake-model"]
        with (root / "daemon.log").open("w+") as stdio, subprocess.Popen(
                base + ["serve", "--socket", str(sock)], env=env, cwd=work, stdout=stdio,
                stderr=subprocess.STDOUT) as daemon:
            try:
                wait_for(sock.exists, "private daemon socket")
                red, blue = (png(rgb) for rgb in (b"\xff\x00\x00", b"\x00\x00\xff"))
                hashes = [hashlib.sha256(data).hexdigest() for data in (red, blue)]
                attachments = [("image/png", base64.b64encode(data).decode()) for data in (red, blue)]
                with Client(sock, work) as sender:
                    sender.turn(2, "[e2e:image-share-root] sidebar screenshot [#image 1] compare [#image 2]", attachments)
                    root_input = observe(log, "[e2e:image-share-root]")
                    ids = list(dict.fromkeys(re.findall(r"img_[0-9a-f]{32}", json.dumps(root_input))))
                    assert len(ids) == 2, root_input
                    spawn = observe(log, "[e2e:image-share-worker]")
                    observed = [part["type"] for part in spawn] if isinstance(spawn, list) else ["text"]
                    assert observed[:4] == ["text", "image_url", "text", "image_url"], spawn
                    assert "first" in spawn[0]["text"] and "second" in spawn[2]["text"], spawn
                    assert [image_part(part) for part in spawn if part["type"] == "image_url"] == hashes, spawn
                    wait_for((control / "image-share-worker.held").exists, "worker provider gate")
                    sender.turn(3, f"[e2e:image-share-dm:{ids[1]}]")
                    (control / "image-share-worker.release").touch()
                    dm = observe(log, "fixture DM before")
                    assert [part["type"] for part in dm][:3] == ["text", "image_url", "text"], dm
                    assert image_part(dm[1]) == hashes[1] and "fixture DM after" in dm[2]["text"], dm
                    # The running worker takes the DM at its next safe point: right
                    # after its first tool round, with tool rounds still to come.
                    first_dm, copies = next(worker_dm_requests(log))
                    tools = {m.get("tool_call_id"): i for i, m in enumerate(first_dm["messages"])
                             if m["role"] == "tool"}
                    assert "call_image_share_nested_lane" in tools and "call_image_share_nested" not in tools, tools
                    assert copies == [len(first_dm["messages"]) - 1], copies
                    assert copies[0] > tools["call_image_share_nested_lane"], copies
                    nested = observe(log, "[e2e:image-share-grandchild]")
                    assert [image_part(part) for part in nested if part["type"] == "image_url"] == hashes[:1], nested
                    sender.turn(4, "[e2e:image-share-unknown]")
                    unknown = observe(log, "img_00000000000000000000000000000000", "tool", "call_image_share_unknown")
                    assert re.search(r"unknown|not found|inaccessible", json.dumps(unknown), re.I), unknown
                    with Client(sock, work) as reader:
                        assert reader.session != sender.session
                        reader.turn(2, f"[e2e:image-share-reader:{sender.session}:{ids[0]}]")
                        query = observe(log, "sidebar screenshot", "tool", "call_image_share_query")
                        listing = observe(log, "compare", "tool", "call_image_share_listing")
                        assert all(key in json.dumps(query) for key in (ids[0], sender.session, "width", "height")), query
                        assert all(key in json.dumps(listing) for key in ids), listing
                        read_result = observe(log, f"Session image [#{ids[0]}]", "tool", "call_image_share_read")
                        read = observe(log, f"Attached image associated with the preceding tool result: [#{ids[0]}]")
                        assert any(part["type"] == "image_url" and image_part(part) == hashes[0] for part in read), read
                spawn_result = observe(log, "Spawned new agent:", "tool", "call_image_share_spawn")
                worker_id = re.search(r"Spawned new agent: (session_[\w-]+)", spawn_result)[1]
                with Client(sock, work / "worker", worker_id) as worker:
                    assert worker.session == worker_id
                    worker.send(type="get_history", id=5)
                    history = worker.until(lambda e: e.get("type") == "history" and e.get("id") == 5)
                    row = next(m["content"] for m in history["messages"] if m["role"] == "user"
                               and "[e2e:image-share-worker]" in m["content"])
                    local = re.search(r"first \[#(img_[0-9a-f]{32})\] second \[#(img_[0-9a-f]{32})\]", row)
                    assert local is not None and set(local.groups()).isdisjoint(ids), row
                    assert "Attached session images:" not in row, row
                    local_images = [image for image in history["images"]
                                    if image.get("session_image", {}).get("image_id") in local.groups()]
                    assert len(local_images) == 2 and all(
                        image["source"]["kind"] == "user_input" and image["anchor"]["kind"] == "user_prompt"
                        for image in local_images), local_images
                    dm_index, dm_row = next((index, message) for index, message in enumerate(history["messages"])
                                            if "fixture DM before" in message["content"])
                    assert dm_row["role"] == "system", dm_row
                    dm_image = next(image for image in history["images"]
                                    if image.get("history_message_index") == dm_index
                                    and f'[#{image["session_image"]["image_id"]}]' in dm_row["content"])
                    assert dm_image.get("anchor") is None, dm_image
                assert not any("unknown fixture [#img_00000000000000000000000000000000]" in str(message["content"])
                               for line in log.read_text().splitlines() for message in json.loads(line)["messages"]
                               if message["role"] == "user"), "unknown image message was delivered"
                # The closed turn must not deliver the injected DM a second time.
                dm_requests = list(worker_dm_requests(log))
                assert len(dm_requests) >= 2 and all(len(copies) == 1 for _, copies in dm_requests), [
                    copies for _, copies in dm_requests]
                # Only decoded content-addressed payloads have a SHA-256 file name.
                blobs = [p for p in jcode.rglob("*") if p.is_file() and p.name in hashes]
                assert sorted(p.name for p in blobs) == sorted(hashes), blobs
                transcripts = [path.read_text() for path in (jcode / "sessions").glob("*.json*")]
                assert all(any(encoded in transcript for transcript in transcripts) for _, encoded in attachments)
                assert not any("jcode-blob:sha256:" in transcript or '"display_role":"swarm"' in transcript
                               for transcript in transcripts)
                evidence.write_text(json.dumps({"root": sender.session, "reader": reader.session,
                    "ids": ids, "spawn_request_user_content": spawn, "dm_request_user_content": dm,
                    "nested_lane_request_user_content": nested,
                    "worker_history_prompt": row,
                    "worker_history_images": [{k: v for k, v in image.items() if k != "data"} for image in local_images],
                    "query": query, "session_listing": listing, "read_tool_result": read_result,
                    "read_result_user_content": read,
                    "unknown": unknown, "content_hashes": hashes}, indent=2) + "\n")
            except Exception:
                if log.exists():
                    evidence.with_suffix(".failed.jsonl").write_text(log.read_text())
                stdio.seek(0)
                print(stdio.read()[-4000:], file=sys.stderr)
                raise
            finally:
                daemon.terminate()
                daemon.wait(timeout=15)
                provider.terminate()


if __name__ == "__main__":
    if len(sys.argv) != 3:
        raise SystemExit("usage: accept-image-sharing.py BUILT_JCODE EVIDENCE_JSON")
    with tempfile.TemporaryDirectory(prefix="ji-", dir="/tmp") as isolated:
        proof(Path(sys.argv[1]), Path(sys.argv[2]).resolve(), Path(isolated))
    print("PASS: ordered spawn and DM, nested lane, unknown marker rejection, cross-session search/read, blob deduplication")
