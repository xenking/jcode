# /// script
# requires-python = ">=3.11"
# dependencies = ["tiktoken==0.14.0"]
# ///
"""Replay the same tool sequence against two isolated CLI artifacts."""

import argparse
import importlib.machinery
import importlib.util
import json
from pathlib import Path
import subprocess
from types import SimpleNamespace

import tiktoken


def load_harness(repo):
    path = repo / ".jcode/skills/verify-jcode/scripts/verify-jcode"
    loader = importlib.machinery.SourceFileLoader("verify_jcode", str(path))
    module = importlib.util.module_from_spec(importlib.util.spec_from_loader(loader.name, loader))
    loader.exec_module(module)
    return module


def run(harness, binary, evidence, expected):
    args = SimpleNamespace(binary=binary, evidence=evidence, rows=40, cols=120,
                           loopback_exec_worker=False, extra_config=None)
    harness.launch(args)
    probe = harness.Harness(evidence)
    try:
        argv = [str(probe.binary), "--no-update", "--no-selfdev", "--provider", "openai-compatible",
                "--model", "fake-model", "--socket", str(probe.root / "app.sock"), "run", "--json",
                "--", "[e2e:todo-receipt] Verify a snapshot from this isolated plan."]
        result = subprocess.run(argv, cwd=probe.root / "workspace", env=probe.env,
                                text=True, capture_output=True, timeout=60)
        (evidence / "todo-receipt.stdout").write_text(result.stdout)
        (evidence / "todo-receipt.stderr").write_text(result.stderr)
        (evidence / "todo-receipt.command.json").write_text(json.dumps({"argv": argv, "exit_code": result.returncode}))
        if result.returncode or set(json.loads(result.stdout).get("text", "").split()) != {expected}:
            raise RuntimeError(f"Expected {expected}, see {evidence / 'todo-receipt.stdout'}")
        replies = {}
        for line in (evidence / "provider.jsonl").read_text().splitlines():
            for message in json.loads(line)["messages"]:
                call_id = message.get("tool_call_id", "")
                if message["role"] == "tool" and call_id.startswith("call_receipt_"):
                    replies[call_id] = message["content"]
        tokenizer = tiktoken.get_encoding("o200k_base")
        todo = [body for call_id, body in replies.items() if call_id != "call_receipt_13"]
        if len(todo) != 13:
            raise RuntimeError(f"Expected 13 todo outputs at {evidence}; got {len(todo)}")
        return {"todo_tokens": sum(len(tokenizer.encode_ordinary(body)) for body in todo),
                "read_result_count": int("call_receipt_13" in replies)}
    finally:
        probe.cleanup()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--before", required=True, type=Path)
    parser.add_argument("--after", required=True, type=Path)
    parser.add_argument("--evidence", required=True, type=Path)
    args = parser.parse_args()
    harness = load_harness(Path(__file__).resolve().parents[1])
    before = run(harness, args.before, args.evidence / "before", "TODO_RECEIPT_BASELINE")
    after = run(harness, args.after, args.evidence / "after", "TODO_RECEIPT_REOPENED")
    if before["read_result_count"] != 0 or after["read_result_count"] != 1 or after["todo_tokens"] >= before["todo_tokens"]:
        raise RuntimeError(f"Unexpected paired runtime outputs: {before!r} {after!r}")
    print(json.dumps({"before": before, "after": after}, indent=2))


if __name__ == "__main__":
    main()
