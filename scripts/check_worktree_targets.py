#!/usr/bin/env python3
"""Show, and gate, the build output that agent worktrees pile up.

    scripts/check_worktree_targets.py            # per-worktree report, biggest first
    scripts/check_worktree_targets.py --check    # exit 1 on a private cargo target
    scripts/check_worktree_targets.py --ensure   # write the shared-target config

Worktrees must build into the one shared cargo target. Cargo merges
`.cargo/config.toml` from every ancestor directory, so a config in the worktree
root (`~/.jcode/wt/.cargo/config.toml`) covers plain `cargo`, `justrust` and
rust-analyzer in every worktree below it. A worktree that still grew its own
cargo target (found by its CACHEDIR.TAG, not by the name `target`) got there
through an explicit CARGO_TARGET_DIR or `--target-dir`, or sits outside the root.
Node worktrees (`node_modules`, `.openbot-build`) are reported too: no cargo
setting can shrink those.
"""

from __future__ import annotations

import argparse
import os
import subprocess
import sys
from pathlib import Path

HOME = Path(os.environ.get("JCODE_HOME") or Path.home() / ".jcode")
SHARED_TARGET = HOME / "shared-build" / "target"
DEFAULT_ROOTS = [HOME / "wt", Path("/private/tmp")]
CACHEDIR_SIGNATURE = b"Signature: 8a477f597d28d172789f06886806bc55"
NODE_DIRS = {"node_modules", ".openbot-build"}
CONFIG_TEXT = (
    "# Every worktree below builds into the shared target, not a private target/\n"
    "# (scripts/check_worktree_targets.py --check enforces this).\n"
    f'[build]\ntarget-dir = "{SHARED_TARGET}"\n'
)


def du_gb(path: Path) -> float:
    out = subprocess.run(["du", "-sk", str(path)], capture_output=True, text=True).stdout.split()
    return int(out[0]) / 1048576 if out else 0.0


def is_cargo_target(path: Path) -> bool:
    """rustc's probe cache, or CACHEDIR.TAG beside a build tree.

    CACHEDIR.TAG alone is not enough: pytest, uv, vite and SwiftPM write it too.
    """
    try:
        if (path / ".rustc_info.json").is_file():
            return True
        tag = path / "CACHEDIR.TAG"
        return (
            tag.is_file()
            and tag.read_bytes()[:64].startswith(CACHEDIR_SIGNATURE)
            and any((path / profile / ".fingerprint").is_dir() for profile in ("debug", "release"))
        )
    except OSError:
        return False


def find_build_dirs(entry: Path, max_depth: int = 4) -> tuple[list[Path], list[Path]]:
    """(cargo targets, node dirs) below entry, recognised by content, not name."""
    if is_cargo_target(entry):
        return [entry], []
    cargo, node = [], []
    stack = [(entry, 0)]
    while stack:
        directory, depth = stack.pop()
        try:
            children = [c for c in directory.iterdir() if c.is_dir() and not c.is_symlink()]
        except OSError:
            continue
        for child in children:
            if is_cargo_target(child):
                cargo.append(child)
            elif child.name in NODE_DIRS:
                node.append(child)
            elif depth + 1 < max_depth and child.name != ".git":
                stack.append((child, depth + 1))
    return cargo, node


def configured_target(directory: Path) -> Path | None:
    """The target-dir cargo would pick from config files above `directory`."""
    for ancestor in [directory, *directory.parents]:
        for name in ("config.toml", "config"):
            config = ancestor / ".cargo" / name
            if not config.is_file():
                continue
            for line in config.read_text(errors="replace").splitlines():
                key, _, value = line.partition("=")
                if key.strip() == "target-dir":
                    return Path(value.strip().strip('"').strip("'"))
    return None


def uses_shared_target(directory: Path) -> bool:
    return configured_target(directory) == SHARED_TARGET


def git_state(entry: Path) -> str:
    if not (entry / ".git").exists():
        return "-"
    merged = subprocess.run(
        ["git", "-C", str(entry), "merge-base", "--is-ancestor", "HEAD", "origin/master"],
        capture_output=True,
    ).returncode == 0
    return "merged" if merged else "open"


def scan(roots: list[Path]) -> list[dict]:
    rows = []
    for root in roots:
        if not root.is_dir():
            continue
        for entry in sorted(root.iterdir()):
            if not entry.is_dir() or entry.is_symlink() or entry.name.startswith("."):
                continue
            cargo, node = find_build_dirs(entry)
            if not cargo and not node:
                continue
            rows.append({
                "path": entry,
                "cargo": [(p, du_gb(p)) for p in cargo],
                "node": sum(du_gb(p) for p in node),
                "git": git_state(entry),
                "shared": uses_shared_target(entry),
            })
    return rows


def private_targets(rows: list[dict], cap_gb: float) -> list[str]:
    return [
        f"{path}: private cargo target {gb:.1f} GB (cap {cap_gb:g} GB); build through justrust, "
        f"drop CARGO_TARGET_DIR/--target-dir, or rm -rf it"
        for row in rows
        for path, gb in row["cargo"]
        if gb > cap_gb and path != SHARED_TARGET
    ]


def ensure_config(root: Path) -> bool:
    config = root / ".cargo" / "config.toml"
    if config.exists():
        return False
    config.parent.mkdir(parents=True, exist_ok=True)
    config.write_text(CONFIG_TEXT)
    return True


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("roots", nargs="*", type=Path, help="worktree roots (default ~/.jcode/wt and /private/tmp)")
    parser.add_argument("--check", action="store_true", help="exit 1 if a worktree has a private cargo target")
    parser.add_argument("--ensure", action="store_true", help="write the shared-target config into ~/.jcode/wt")
    parser.add_argument("--cap-gb", type=float, default=2.0)
    args = parser.parse_args(argv)
    roots = args.roots or DEFAULT_ROOTS
    if args.ensure and ensure_config(HOME / "wt"):
        print(f"wrote {HOME / 'wt/.cargo/config.toml'}")
    rows = scan(roots)
    rows.sort(key=lambda r: -(sum(g for _, g in r["cargo"]) + r["node"]))
    print(f"{'GB':>6}  {'cargo':>6} {'node':>6}  git     shared  path")
    for row in rows:
        cargo = sum(g for _, g in row["cargo"])
        print(f"{cargo + row['node']:6.1f}  {cargo:6.1f} {row['node']:6.1f}  "
              f"{row['git']:<7} {'yes' if row['shared'] else 'NO':<6}  {row['path']}")
    problems = private_targets(rows, args.cap_gb)
    if not uses_shared_target(HOME / "wt" / "x"):
        problems.append(f"{HOME / 'wt'}: no .cargo/config.toml pointing at {SHARED_TARGET} (run --ensure)")
    for problem in problems:
        print(f"PROBLEM {problem}", file=sys.stderr)
    return 1 if args.check and problems else 0


if __name__ == "__main__":
    sys.exit(main())
