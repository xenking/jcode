#!/usr/bin/env python3
"""Stage example-only measurement in a clean, detached worktree of the control commit."""
import argparse
from pathlib import Path
import os
import shutil
import subprocess

from runner import require


def stage(destination, base):
    def git(*args):
        return subprocess.check_output(["git", "-C", destination, *args], text=True).strip()
    require(destination == Path(git("rev-parse", "--show-toplevel")).resolve() and
            git("rev-parse", "HEAD") == base and git("rev-parse", "--abbrev-ref", "HEAD") == "HEAD"
            and git("status", "--porcelain") == "", "expected a clean detached control worktree")
    script = Path(__file__).resolve()
    where = Path("crates/jcode-app-core/examples")
    source = script.parents[2] / where
    target = destination / where
    require(target.resolve() == target and target.is_relative_to(destination), "unexpected output directory")
    target.mkdir(exist_ok=True)
    names = ("native_context_replay.rs", "native_context_replay")
    require(not any((target / n).exists() or (target / n).is_symlink() for n in names),
            "refusing to overwrite a pre-existing probe")
    (target / names[1]).mkdir()
    shutil.copyfile(source / names[0], target / names[0])
    for filename in ("artifacts.rs", "dispatch.rs", "relevance.rs"):
        shutil.copyfile(source / names[1] / filename, target / names[1] / filename)
    # Use the same pre-call features on both sides. Only the candidate can
    # bind those features to a product ranking policy.
    intent = source.parent / "src/context_selection/intent.rs"
    shutil.copyfile(intent, target / names[1] / "intent.rs")
    adapter = script.with_name("control_arm.rs").read_text()
    path_attr = f'#[path = "{os.path.relpath(intent, script.parent)}"]'
    require(adapter.count(path_attr) == 1, "control goal module has changed")
    (target / names[1] / "arm.rs").write_text(adapter.replace(path_attr, '#[path = "intent.rs"]'))


if __name__ == "__main__":
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--destination", type=Path, required=True)
    parser.add_argument("--base", required=True)
    opts = parser.parse_args()
    stage(opts.destination.resolve(), opts.base)
