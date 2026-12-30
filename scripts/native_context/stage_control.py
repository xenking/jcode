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
    for filename in ("artifacts.rs", "dispatch.rs", "arm.rs"):
        src = script.with_name("control_arm.rs") if filename == "arm.rs" else source / names[1] / filename
        shutil.copyfile(src, target / names[1] / filename)


if __name__ == "__main__":
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--destination", type=Path, required=True)
    parser.add_argument("--base", required=True)
    opts = parser.parse_args()
    stage(opts.destination.resolve(), opts.base)
