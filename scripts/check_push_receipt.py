#!/usr/bin/env python3
"""Refuse a push of untested runtime code to the fork's primary branch.

Runs from `.githooks/pre-push` in xenking/jcode and xenking/jcode-desktop. Git
passes the remote and its URL as arguments and one line per ref on stdin, so
the destination is exact and no command text is parsed.

Only `master` and `main` are checked, so other branches push freely. A push
passes when a runtime receipt covers every runtime file it changes: a passing
`scripts/accept-smoke.py` receipt, or a cleaned verify-jcode or
verify-jcode-desktop run with a passing drive or proof. A receipt for another
commit counts while those files are identical in both.
"""

import json
import os
from pathlib import Path
import re
import subprocess
import sys

GATED_URL = re.compile(r"github\.com[:/]+xenking/jcode(-desktop)?(\.git)?/?$")
GATED_REFS = {"refs/heads/master", "refs/heads/main"}
# Files that never reach a shipped binary. A script embedded with include_str!
# does reach one, so `runtime_files` takes it back out of this set.
NOT_RUNTIME = re.compile(
    r"\.md$|^(docs|scripts|tests|\.github|\.githooks|\.jcode)/|/tests/|(^|[/_])tests?\.rs$"
)
EMBEDDED = re.compile(r"include_(?:str|bytes)!\([^)]*?(scripts/[^\"]+)\"")
# Set by xk-upstream-sync.sh, which runs its own checks before the push. The
# nightly wrapper smokes the merged pair before it installs anything.
SYNC_ENV = "JCODE_PUSH_CHECKED_BY"
SYNC_VALUE = "xk-upstream-sync"


def git(*args, stdin=None):
    # A receipt often names a commit of the sibling repository. Never fetch it.
    env = {**os.environ, "GIT_NO_LAZY_FETCH": "1"}
    return subprocess.run(["git", *args], capture_output=True, text=True, env=env, input=stdin)


def known_commits(names):
    """Those of `names` that this repository has as commits, from one git process."""
    found = git("cat-file", "--batch-check=%(objecttype)",
                stdin="".join(f"{name}^{{commit}}\n" for name in names)).stdout.splitlines()
    return [name for name, kind in zip(names, found) if kind == "commit"]


def runtime_files(base, sha):
    diff = git("diff", "--name-only", "--no-renames", "-z", base, sha)
    if diff.returncode:
        raise ValueError(f"cannot compare {base[:12]} with {sha[:12]}: {diff.stderr.strip()}")
    files = [name for name in diff.stdout.split("\0") if name]
    embedded = set()
    if any(name.startswith("scripts/") for name in files):
        found = git("grep", "-hE", r"include_(str|bytes)!\(.*scripts/", sha, "--", "*.rs")
        embedded = set(EMBEDDED.findall(found.stdout))
    return [name for name in files if name in embedded or not NOT_RUNTIME.search(name)]


def load(path):
    try:
        value = json.loads(path.read_text())
    except (OSError, ValueError):
        return {}
    return value if isinstance(value, dict) else {}


def verified_commits(home, top):
    """Commits that a passing runtime receipt names, in either repository."""
    commits = set()
    for path in (home / "rollout-acceptance").glob("*.json"):
        receipt = load(path)
        if receipt.get("result") == "PASS":
            commits.update((receipt.get("pair") or {}).values())
    for root in (home / "verification-evidence", home / "scratch", top / "target"):
        for path in root.glob("*/run.json"):
            run = load(path)
            if run.get("cleaned") is not True and run.get("phase") != "cleaned":
                continue
            if not (
                any(load(p).get("status") == "passed" for p in path.parent.glob("drive-*.json"))
                or any(load(p).get("passed") is True for p in path.parent.glob("*-proof.json"))
            ):
                continue
            commits.add(run.get("repo_head"))
            commits.update((s or {}).get("head") for s in (run.get("sources") or {}).values())
    return {c for c in commits if isinstance(c, str) and re.fullmatch(r"[0-9a-f]{40}", c)}


def refusal(remote, line, home, top):
    """Why this ref update may not be pushed, or None."""
    _, sha, remote_ref, remote_sha = line.split()
    if remote_ref not in GATED_REFS or not sha.strip("0"):
        return None
    branch = remote_ref.removeprefix("refs/heads/")
    base = f"{remote}/{branch}"
    if remote_sha.strip("0") and known_commits([remote_sha]):
        base = remote_sha
    elif not known_commits([base]):
        return f"{base} is not known locally. Run git fetch first."
    files = runtime_files(base, sha)
    if not files:
        return None
    for commit in known_commits(sorted(verified_commits(home, top))):
        if not git("diff", "--quiet", commit, sha, "--", *files).returncode:
            return None
    shown = ", ".join(files[:3]) + (f" and {len(files) - 3} more" if len(files) > 3 else "")
    return (
        f"{sha[:12]} changes runtime code on {branch} ({shown}) and no passing runtime "
        "receipt covers it.\nCommit, then run /verify-jcode or /verify-jcode-desktop and drive "
        "the changed feature, or run scripts/accept-smoke.py for the commit pair. Then push "
        "again. Pushing to another branch needs no receipt."
    )


def main():
    remote, url = sys.argv[1:3]
    updates = [line for line in sys.stdin.read().splitlines() if line.strip()]
    home = Path(os.environ.get("JCODE_HOME") or Path.home() / ".jcode")
    if not GATED_URL.search(url) or os.environ.get(SYNC_ENV) == SYNC_VALUE:
        return 0
    if (home / "push-verify-skip").exists():
        print("Push receipt: skipped, the owner created push-verify-skip", file=sys.stderr)
        return 0
    top = Path(git("rev-parse", "--show-toplevel").stdout.strip() or ".")
    for line in updates:
        try:
            reason = refusal(remote, line, home, top)
        except ValueError as error:
            reason = str(error)
        if reason:
            print(f"Push receipt: {reason}", file=sys.stderr)
            return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
