#!/usr/bin/env python3
"""One-time migration from a daemon that cannot protect Responses connections.

Select an accepted, prepared CLI for the next normal start. Never stop, reload,
or send work to the current daemon; its generation can differ from the channels.
"""
import argparse
from contextlib import ExitStack
import fcntl
import importlib.util
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile

spec = importlib.util.spec_from_file_location("legacy", Path(__file__).with_name("bootstrap-legacy-rollout.py"))
legacy = importlib.util.module_from_spec(spec)
spec.loader.exec_module(legacy)

def sha(binary):
    value = json.loads(subprocess.check_output([binary, "version", "--json"], text=True))["git_hash"]
    if not re.fullmatch(r"[0-9a-f]{40}", value):
        raise ValueError("binary must report a full git hash")
    return value

def select(home, binary, cli, desktop):
    builds = home / "builds"
    label = cli[:9]
    receipt = json.loads((home / "rollout-acceptance" / f"{cli}-{desktop}.json").read_text())
    flows = ("send", "queue_while_busy", "btw", "ask_answer", "image_paste", "transcript_scroll", "restart_restore")
    if (receipt.get("schema") != 1 or receipt.get("result") != "PASS"
            or receipt.get("pair") != {"cli": cli, "desktop": desktop}
            or receipt.get("flows") != dict.fromkeys(flows, "PASS")):
        raise ValueError("no PASS receipt for the exact CLI/Desktop pair")
    if sha(binary) != cli:
        raise ValueError("prepared binary differs from accepted CLI")
    target = builds / "versions" / label / "jcode"
    rollout = home / "rollout"
    with ExitStack() as stack:
        # Same locks and lock families as rollout_owner and its daemon executor.
        for fname, lock in (("handoff.lock", fcntl.lockf), ("preparation.lock", fcntl.flock), ("executor.lock", fcntl.lockf)):
            handle = stack.enter_context((rollout / fname).open("a+b"))
            lock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
        journal = rollout / "journal.json"
        if journal.exists() and json.loads(journal.read_text())["phase"] not in ("completed", "failed", "rolled_back"):
            raise RuntimeError("another rollout is active")
        target.parent.mkdir(parents=True, exist_ok=True)
        if not target.exists():
            with tempfile.NamedTemporaryFile(dir=target.parent, prefix=".incoming-") as temporary:
                with binary.open("rb") as source:
                    shutil.copyfileobj(source, temporary)
                temporary.flush()
                os.fchmod(temporary.fileno(), 0o755)
                os.fsync(temporary.fileno())
                os.link(temporary.name, target)
            legacy.sync_directory(target.parent)
        if sha(target) != cli:
            raise ValueError("immutable target does not match requested commit")
        previous = {}
        for channel in ("shared-server", "current"):
            link = builds / channel / "jcode"
            previous[channel] = str(link.resolve(strict=True))
        if all(Path(old) == target for old in previous.values()):
            return
        legacy.atomic_text(rollout / "cold-start-previous.json", json.dumps(previous))
        for channel in previous:
            directory = builds / channel
            with tempfile.TemporaryDirectory(dir=directory, prefix=".select-") as tmp:
                pending = Path(tmp) / "jcode"
                pending.symlink_to(target)
                os.replace(pending, directory / "jcode")
            legacy.sync_directory(directory)
            legacy.atomic_text(builds / f"{channel}-version", label)

if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--binary", required=True, type=Path)
    ap.add_argument("--jcode-sha", required=True)
    ap.add_argument("--desktop-sha", required=True)
    args = ap.parse_args()
    if not all(re.fullmatch(r"[0-9a-f]{40}", v) for v in (args.jcode_sha,args.desktop_sha)):
        ap.error("full git hashes required")
    select(Path(os.environ.get("JCODE_HOME", Path.home()/".jcode")).resolve(), args.binary.resolve(strict=True), args.jcode_sha, args.desktop_sha)
    print("Selected for the next normal daemon start. No reload or Desktop swap was requested.")
