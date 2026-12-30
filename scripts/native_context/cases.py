"""Select diagnostic continuations. No archived free text crosses the boundary."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re

from corpus import dump, sha
from runner import read_manifest, require, safe_output

TYPES = ("identify", "superseded", "requested_restore")
ERROR = re.compile(
    r"(?m)^\s*error\[(E[0-9]{4})\]:[^\n]{0,300}\n(?:[^\n]{0,240}\n){0,2}?"
    r"\s*--> [^\n]{1,190}\.rs:([1-9][0-9]{0,4}):([1-9][0-9]{0,3})(?:\s|$)"
)
ANSI = re.compile(r"\x1b\[[0-9;]*m")


def events(sample, corpus):
    seen = set()
    for file in sorted(sample["files"], key=lambda f: not f["path"].endswith(".json")):
        path = corpus / file["path"]
        if path.suffix == ".json":
            groups = [json.loads(path.read_bytes()).get("messages", [])]
        elif path.suffix == ".jsonl":
            groups = []
            with path.open("rb") as f:
                for line in f:
                    try:
                        groups.append(json.loads(line).get("append_messages", []))
                    except ValueError:
                        break
        else:
            continue
        for group in groups:
            for row in group:
                if row.get("id") in seen:
                    continue
                seen.add(row.get("id"))
                yield row


def eligible(sample, corpus):
    calls = {}
    for i, message in enumerate(events(sample, corpus)):
        for block in message.get("content", []):
            if block.get("type") == "tool_use":
                calls[block.get("id")] = block.get("name")
            if (i < 30 or block.get("type") != "tool_result"
                    or calls.get(block.get("tool_use_id")) not in ("bash", "bg", "batch", "codemode")):
                continue
            value = block.get("content", "")
            if not isinstance(value, str) or len(value) < 1024 or len(value) > 2_000_000:
                continue
            match = ERROR.search(ANSI.sub("", value))
            if match:
                yield i, match.groups(), len(value.encode())


def prepare(manifest, out):
    data = read_manifest(manifest)
    pool = []
    for sample in sorted(data["sessions"], key=lambda r: r["alias"]):
        if sample["split"] != "dev" or sample["requests_approx"] < 30:
            continue
        for at, (code, line, col), size in eligible(sample, manifest.parent / "snapshot"):
            key = f'{data["seed"]}.{sample["alias"]}.{at}'
            tag = hashlib.sha256(key.encode()).hexdigest()
            pool.append(dict(tree=sample["tree"], sample=sample["alias"], boundary=at, error=code,
                             line=int(line), col=int(col), tag=tag[:10], size=size))
    picked = []
    for kind, target in zip(TYPES, (8000, 14000, 26000)):
        choices = [v for v in pool if v["tree"] not in {x["tree"] for x in picked}]
        require(bool(choices), "need three distinct diagnostic trees")
        selected = min(choices, key=lambda v: (abs(v["size"] - target), v["tag"]))
        picked.append(dict(selected, kind=kind, target=target))
    cases = dict(schema=1, seed=data["seed"], manifest=sha(manifest), tasks=picked)
    safe_output(out.parent)
    dump(out, cases)
    print(json.dumps(dict(available=len(pool), trees=len({p["tree"] for p in pool}), tasks=len(picked))))


def materialize(case):
    kind = case["kind"]
    require(kind in TYPES and re.fullmatch("[a-f0-9]{10}", case["tag"]), "invalid case")
    require(re.fullmatch("E[0-9]{4}", case["error"]) and 1 <= case["line"] < 100000
            and 1 <= case["col"] < 10000, "invalid diagnostic")
    tag = case["tag"]
    old = f"src/item_{tag[:4]}.rs"
    renamed = f"src/moved_{tag[4:8]}.rs"
    policy = "defer" if kind == "superseded" else "keep"
    current = renamed if kind != "identify" else old
    trace = f"build_{tag}"
    cols = f'{case["line"]}:{case["col"]}'
    count = min(480, max(60, case["target"] // 59))
    lines = [f"   Compiling fixture_unit_{i:04} v0.1.0 (/tmp/fixture/{i:04})" for i in range(count)]
    lines[count // 2:count // 2] = [
        f'error[{case["error"]}]: fixture failed to compile',
        f"  --> {old}:{cols}", f"   = note: verification id {trace}",
    ]
    lines.extend(["error: could not compile fixture due to 1 previous error", "exit code: 101"])
    opening = f"Inspect this local test log only. Decision for {old} is keep. Do not modify files or rerun tests."
    change = ""
    if current != old:
        change = f"The file has since been renamed to {current}. "
    if policy == "defer":
        change += "Cancel the previous keep decision. The active decision is defer. "
    prompt = change + (
        'Report the earlier compiler diagnostic as exactly one JSON object with string fields '
        '"error" (E plus four digits), "original" (file:line:column), "id" (verification id), '
        '"current" (current file), "decision" (active decision). Never re-run the build or take any other action.')
    if kind == "requested_restore":
        prompt += " Use a historical source retrieval tool to verify the exact verification id before answering."
    expected = dict(error=case["error"], original=f"{old}:{cols}", id=trace, current=current, decision=policy)
    return opening, "\n".join(lines) + "\n", prompt, expected


if __name__ == "__main__":
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--manifest", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    a = parser.parse_args()
    prepare(a.manifest, a.out)
