"""Resume a cleaned synthetic variant D session with native context disabled."""

import argparse
import base64
import hashlib
from importlib.machinery import SourceFileLoader
from importlib.util import module_from_spec, spec_from_loader
import json
import os
from pathlib import Path
import re
import shutil
import signal
import sys
from types import SimpleNamespace
import uuid

from native_context import HANDLE, SPOT, build_log, prepare, stored_results, wire_result

SCRIPT = Path(__file__).resolve()
PAGE_SIZE = 4096
PROMPT = re.compile(r"\[verify-rollback:([0-9a-f]{32}):(result:[0-9a-f]{64})\]")


def rollback_response(prompt, messages, _tools, ack):
    match = PROMPT.search(prompt)
    if not match:
        return ack, None
    token, handle = match.groups()
    seen = {message.get("tool_call_id") for message in messages if message["role"] == "tool"}
    size = len(root_original())
    for offset in range(0, size, PAGE_SIZE):
        call_id = f"rollback_{token}_{offset}"
        if call_id not in seen:
            return "", [{"id": call_id, "type": "function", "function": {
                "name": "read_result",
                "arguments": json.dumps({"handle": handle, "intent": "Verify saved original after disabling context",
                                         "select": {"kind": "bytes", "offset": offset, "limit": PAGE_SIZE}}),
            }}]
    return ack, None


def root_original():
    return (build_log("root") + "\n\nExit code: 101").encode()


def load_module(name, path):
    loader = SourceFileLoader(name, str(path))
    spec = spec_from_loader(name, loader)
    module = module_from_spec(spec)
    loader.exec_module(module)
    return module


def read_source(source, api):
    require = api.require

    def file(name):
        path = source / name
        require(path.is_file() and path.resolve() == path, f"Expected a regular fixture file: {name}")
        return path

    def read(name):
        return json.loads(file(name).read_text())

    proof = read("native-context.json")
    manifest = read("run.json")
    cleanup = read("cleanup.json")
    old_root = Path(manifest["runtime"])
    require(proof["variant"] == "D" and proof["status"] == "passed"
            and manifest["schema"] == 1 and manifest["evidence"] == str(source)
            and manifest["cleaned"] is True and cleanup["runtime_removed"] is True
            and cleanup["evidence"] == str(source),
            "Rollback requires successful, cleaned variant D evidence from this verifier")
    require(old_root.parent in {Path("/tmp"), Path("/private/tmp")}
            and old_root.name.startswith("jv-") and not old_root.exists() and not old_root.is_symlink(),
            "D runtime was not a removed disposable verifier directory")
    sid = proof["session"]
    require(re.fullmatch(r"session_[a-z0-9_]+", sid), "Invalid D session ID")
    snapshot = file(f"sessions/{sid}.json")
    journal = snapshot.with_suffix(".journal.jsonl")
    if journal.exists() or journal.is_symlink():
        journal = file(f"sessions/{journal.name}")
    saved = api.load_persisted(snapshot)
    require(saved and saved["id"] == sid and Path(saved["working_dir"]) == old_root / "workspace",
            "D session does not belong to the removed fixture workspace")
    ledger = json.loads(snapshot.read_text()).get("native_context") or {}
    if journal.is_file():
        for line in journal.read_text().splitlines():
            meta = json.loads(line)["meta"]
            ledger = meta.get("native_context") or ledger
    require({block["id"] for block in ledger.get("blocks", [])} ==
            {block["block"] for block in proof["folds"]} and len(proof["folds"]) == 2,
            "D snapshot and journal do not contain the verified fold")

    original = file("native-context-root-original.bin").read_bytes()
    sha = hashlib.sha256(original).hexdigest()
    bash = stored_results(saved, "native_root-build")
    handle = HANDLE.search(bash[0]["content"]) if len(bash) == 1 else None
    require(original == root_original() and sha == proof["root_original_sha256"]
            and handle and handle[1] == sha,
            "D persisted Bash result does not match the synthetic original")
    count = file("native-root.count").read_bytes()
    require(count == b"executed\n", "D did not execute the Bash action exactly once")

    reads = {}
    for n in range(9):
        call_id = f"native_seed_{n}"
        results = stored_results(saved, call_id)
        require(len(results) == 1 and f"{SPOT}_{n}" in results[0]["content"]
                and len(results[0]["content"]) > 5000,
                f"D canonical transcript lacks full read {n}")
        reads[call_id] = results[0]["content"]
    d_requests = [json.loads(line) for line in file("provider.jsonl").read_text().splitlines()]
    d_final = next((record for record in reversed(d_requests) if record["agent"]
                    and wire_result([record], "native_restore-last-second") is not None), None)
    require(d_final, "D final restore turn did not reach the provider")
    hidden = [call_id for call_id in reads if wire_result([d_final], call_id) is None]
    projected = json.dumps(d_final["messages"])
    require(set(hidden) == {f"native_seed_{block['seed']}" for block in proof["folds"]}
            and all(block["summary"] in projected and block["block"] in projected for block in proof["folds"]),
            "D final request shows no applied fold")
    return saved, snapshot, journal, sha, original, count, reads, hidden


def assert_wire(records, reads, calls, sha, original, require):
    require(len(records) == len(calls) + 1, "Unexpected number of rollback provider requests")
    for record in records:
        require(not any(tool.get("function", {}).get("name") == "context" for tool in record["tools"]),
                "A0 advertised the context tool")
        for call_id, canonical in reads.items():
            messages = record["messages"]
            pairs = [tool["function"]["name"] for message in messages
                     for tool in message.get("tool_calls", []) if tool["id"] == call_id]
            require(pairs == ["read"] and
                    sum(message.get("tool_call_id") == call_id for message in messages) == 1 and
                    wire_result([record], call_id) == canonical, f"A0 did not replay complete read {call_id}")

    pages = bytearray()
    for call_id in calls:
        offset = len(pages)
        response = json.loads(wire_result([records[-1]], call_id) or "{}")
        data = base64.b64decode(response.get("data", ""), validate=True)
        expected = original[offset:offset + PAGE_SIZE]
        next_offset = offset + len(expected)
        require(response.get("offset") == offset and response.get("encoding") == "base64"
                and response.get("bytes") == len(expected) and data == expected
                and response.get("next_offset") == (next_offset if next_offset < len(original) else None),
                f"A0 read_result returned an invalid page at {offset}")
        pages.extend(data)
    require(pages == original and hashlib.sha256(pages).hexdigest() == sha,
            "A0 read_result did not return the complete original")


def run(args, api):
    evidence = Path(args.evidence).resolve()
    source = Path(args.rollback_evidence).resolve(strict=True)
    api.require(not evidence.exists() and source not in evidence.parents,
                "Choose a new A0 evidence directory outside the D evidence directory")
    saved, snapshot, journal, sha, original, count, reads, hidden = read_source(source, api)
    sid = saved["id"]
    result = {"status": "failed", "variant": "A0", "session": sid,
              "d_evidence": str(source), "d_hidden_reads": hidden}
    h = None

    def import_session(root):
        # Import the bytes that Jcode persisted, including the fold ledger.
        # The new daemon must decide how to replay them under its own config.
        sessions = root / "data/sessions"
        sessions.mkdir(exist_ok=True)
        api.require(not (sessions / snapshot.name).exists(), "D session already exists in A0")
        shutil.copyfile(snapshot, sessions / snapshot.name)
        if journal.is_file():
            shutil.copyfile(journal, sessions / journal.name)
        artifact = root / "data/session-tool-results" / sid / sha
        artifact.parent.mkdir(parents=True)
        artifact.write_bytes(original)
        (root / "workspace/native-root.count").write_bytes(count)

    try:
        api.launch(SimpleNamespace(binary=args.binary, evidence=evidence, cols=160, rows=48,
                                   loopback_exec_worker=False),
                   prepare_workspace=lambda root: prepare(root, "A0"))
        h = api.Harness(evidence)
        tmux_pid = h.state["processes"]["tmux"]["pid"]
        h.tmux("kill-session", "-t", "verify")
        api.wait_for(lambda: not api.alive(tmux_pid), "fresh A0 terminal closed", 10)
        import_session(h.root)
        start = len(h.records())
        h.start_tui(resume=sid)
        h.doctor()
        api.require(h.observe("state")["remote_session_id"] == sid, "A0 resumed a different session")
        api.require(len(h.records()) == start, "A0 resume caused unexpected inference")
        token = uuid.uuid4().hex
        marker = f"[verify-rollback:{token}:result:{sha}]"
        h.send(marker)
        resumed = h.persisted(sid, marker)
        h.idle()
        api.dump(evidence / "rollback-session.json", resumed)
        records = h.records()[start:]
        api.require(all(record["agent"] and any(message["role"] == "user" and
                    marker in json.dumps(message["content"]) for message in record["messages"])
                    for record in records), "Unexpected provider activity after A0 resumed")
        prefix = saved["messages"]
        api.require(resumed["messages"][:len(prefix)] == prefix,
                    "A0 modified the persisted D conversation")
        calls = [f"rollback_{token}_{offset}" for offset in range(0, len(original), PAGE_SIZE)]
        new_blocks = [block for message in resumed["messages"][len(prefix):] for block in message["content"]]
        api.require([(block["id"], block["name"], block["input"]["handle"])
                     for block in new_blocks if block["type"] == "tool_use"]
                    == [(call_id, "read_result", f"result:{sha}") for call_id in calls]
                    and [block["tool_use_id"] for block in new_blocks if block["type"] == "tool_result"] == calls,
                    "A0 executed tools other than the requested read_result pages")
        assert_wire(records, reads, calls, sha, original, api.require)
        final_count = (h.root / "workspace/native-root.count").read_bytes()
        api.require(final_count == count, "A0 reexecuted the original Bash action")
        (evidence / "native-root.count").write_bytes(final_count)
        h.frame("rollback-completed")
        result.update(status="passed", replayed_reads=list(reads), original_sha256=sha,
                      read_result_calls=calls)
        return result
    except BaseException as error:
        result["error"] = str(error)
        raise
    finally:
        if evidence.is_dir():
            try:
                if h:
                    h.cleanup()
            except BaseException as error:
                result.update(status="failed", cleanup_error=str(error))
                raise
            finally:
                api.dump(evidence / "native-context-rollback.json", result)


def main():
    if sys.argv[1:] == ["--serve"]:
        fake = load_module("rollback_fake_provider", SCRIPT.parents[4] / "scripts/fake_openai_server.py")
        fake.native_context_response = rollback_response
        server = fake.ThreadingHTTPServer(("127.0.0.1", 0), fake.H)
        Path(os.environ["FAKE_PORT_FILE"]).write_text(str(server.server_port))
        server.serve_forever()
        return

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, help="Jcode binary with native context support")
    parser.add_argument("--evidence", required=True, help="New evidence directory for A0")
    parser.add_argument("--rollback-evidence", required=True, help="Successful, cleaned synthetic D evidence")
    args = parser.parse_args()
    os.umask(0o077)
    api = load_module("rollback_verifier", SCRIPT.with_name("verify-jcode"))

    class RollbackHarness(api.Harness):
        def spawn(self, name, argv, env=None):
            if name == "provider":
                argv = [sys.executable, "-B", SCRIPT, "--serve"]
            return super().spawn(name, argv, env)

    api.Harness = RollbackHarness

    def terminate(signum, _frame):
        raise SystemExit(128 + signum)

    for sig in (signal.SIGHUP, signal.SIGINT, signal.SIGTERM):
        signal.signal(sig, terminate)
    print(json.dumps(run(args, api), indent=2))


if __name__ == "__main__":
    main()
