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
    def __init__(self, sock, cwd):
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.settimeout(45)
        self.sock.connect(str(sock))
        self.reader = self.sock.makefile("rb")
        self.send(type="subscribe", id=1, working_dir=str(cwd), continue_on_disconnect=True)
        self.session = self.until(lambda e: e.get("type") == "session")["session_id"]
        self.until(lambda e: e.get("type") == "done" and e.get("id") == 1)

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.reader.close()
        self.sock.close()

    def send(self, **event):
        self.sock.sendall(json.dumps(event).encode() + b"\n")

    def until(self, predicate):
        while line := self.reader.readline():
            event = json.loads(line)
            if event.get("type") == "error":
                raise AssertionError(event)
            if predicate(event):
                return event
        raise AssertionError("daemon disconnected")

    def turn(self, index, content, images=()):
        self.send(type="message", id=index, content=content, images=images)
        return self.until(lambda e: e.get("type") == "done" and e.get("id") == index)


def observe(log, needle, role="user"):
    def find():
        for line in log.read_text().splitlines():
            try:
                request = json.loads(line)
            except json.JSONDecodeError:
                continue  # the writer may still be appending the last line
            if not request["agent"]:
                continue
            for message in request["messages"]:
                if message["role"] == role and needle in json.dumps(message["content"]):
                    return message["content"]
        return None
    return wait_for(find, needle)


def image_part(part):
    url = part["image_url"]
    url = url if isinstance(url, str) else url["url"]
    prefix, data = url.split(",", 1)
    assert prefix == "data:image/png;base64", prefix
    return hashlib.sha256(base64.b64decode(data)).hexdigest()


def proof(binary, evidence, root):
    home, jcode, tmp, control, work = [root / name for name in ("home", "jc", "tmp", "ctl", "work")]
    for folder in (home, jcode, tmp, control, work, work / "worker"):
        folder.mkdir(mode=0o700)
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
                    assert [image_part(spawn[i]) for i in (1, 3)] == hashes, spawn
                    sender.turn(3, f"[e2e:image-share-dm:{ids[1]}]")
                    dm = observe(log, "fixture DM before")
                    assert [part["type"] for part in dm][:3] == ["text", "image_url", "text"], dm
                    assert image_part(dm[1]) == hashes[1] and "fixture DM after" in dm[2]["text"], dm
                    sender.turn(4, "[e2e:image-share-unknown]")
                    unknown = observe(log, "img_00000000000000000000000000000000", "tool")
                    assert re.search(r"unknown|not found|inaccessible", json.dumps(unknown), re.I), unknown
                    with Client(sock, work) as reader:
                        assert reader.session != sender.session
                        reader.turn(2, f"[e2e:image-share-reader:{sender.session}:{ids[0]}]")
                        query = observe(log, "sidebar screenshot", "tool")
                        listing = observe(log, "compare", "tool")
                        assert all(key in json.dumps(query) for key in (ids[0], sender.session, "width", "height")), query
                        assert all(key in json.dumps(listing) for key in ids), listing
                        read = observe(log, f"Session image [#{ids[0]}]")
                        assert any(part["type"] == "image_url" and image_part(part) == hashes[0] for part in read), read
                # Only decoded content-addressed payloads have a SHA-256 file name.
                blobs = [p for p in jcode.rglob("*") if p.is_file() and p.name in hashes]
                assert sorted(p.name for p in blobs) == sorted(hashes), blobs
                for transcript in (jcode / "sessions").glob("*.json*"):
                    assert all(encoded not in transcript.read_text() for _, encoded in attachments), transcript
                evidence.write_text(json.dumps({"root": sender.session, "reader": reader.session,
                    "ids": ids, "spawn_request_user_content": spawn, "dm_request_user_content": dm,
                    "query": query, "session_listing": listing, "read_result_user_content": read,
                    "unknown": unknown, "content_hashes": hashes}, indent=2) + "\n")
            except Exception:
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
    print("PASS: ordered spawn and DM, unknown marker rejection, cross-session search/read, blob deduplication")
