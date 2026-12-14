#!/usr/bin/env python3
"""Protect forked Cargo pins during the direct upstream merge."""

import argparse
from pathlib import Path
import re
import subprocess
import sys
from tempfile import TemporaryDirectory
import tomllib
from urllib.parse import urlencode


DEPENDENCIES = {
    "jcode": {
        "crates/jcode-app-core/Cargo.toml": "agentgrep",
        "crates/jcode-tui-mermaid/Cargo.toml": "mermaid-rs-renderer",
    },
    "desktop": {"crates/jcode-desktop-ui/Cargo.toml": "mermaid-rs-renderer"},
}
LOCK = "Cargo.lock"


def git(checkout, *args):
    return subprocess.check_output(["git", "-C", checkout, *args], text=True)


def read(checkout, tree, path):
    # A git dependency or its entire manifest might not exist in the merge base.
    if not git(checkout, "ls-tree", tree, "--", path):
        return ""
    return git(checkout, "show", f"{tree}:{path}")


def dependency(manifest, name):
    return tomllib.loads(manifest).get("dependencies", {}).get(name, {})


def git_selector(dep):
    if not isinstance(dep, dict):
        return None
    for key in ("rev", "tag", "branch"):
        if key in dep:
            return key, dep[key]
    return None


def source_prefix(dep):
    selector = git_selector(dep)
    query = "?" + urlencode([selector]) if selector else ""
    return f"git+{dep['git']}{query}#"


def revision(dep, lock):
    if not isinstance(dep, dict) or "git" not in dep:
        return None
    prefix = source_prefix(dep)
    for package in lock.get("package", []):
        source = package.get("source", "")
        if source.startswith(prefix):
            return source.removeprefix(prefix)
    return dep.get("rev")


def project_manifest(manifest, name, dep, url, rev):
    # Rewrite the existing inline table and leave feature/optional changes in place.
    selector = git_selector(dep)
    if not selector:
        raise ValueError(f"{name}: upstream git dependency must be pinned")
    key, value = selector

    def project(match):
        line = re.sub(rf'''(\bgit[ \t]*=[ \t]*)["']{re.escape(dep['git'])}["']''',
                      lambda m: f'{m[1]}"{url}"', match[0], count=1)
        return re.sub(rf'''\b{key}([ \t]*=[ \t]*)["']{re.escape(value)}["']''',
                      lambda m: f'rev{m[1]}"{rev}"', line, count=1)

    projected = re.sub(rf"(?m)^[ \t]*{re.escape(name)}[ \t]*=[ \t]*\{{[^\n]*", project, manifest)
    expected = tomllib.loads(manifest)
    projected_dep = expected["dependencies"][name]
    del projected_dep[key]
    projected_dep.update(git=url, rev=rev)
    if tomllib.loads(projected) != expected:
        raise ValueError(f"{name}: cannot preserve the fork source in this manifest format; resolve manually")
    return projected


def merge_projected(checkout, path, ours, base, theirs):
    # Only replace the conflicted worktree file if the projected merge is clean.
    # Never discard another edit to the same dependency or adjacent lock entries.
    with TemporaryDirectory(prefix="fork-cargo-") as temp:
        files = [Path(temp) / name for name in ("ours", "base", "theirs")]
        for file, contents in zip(files, (ours, base, theirs)):
            file.write_text(contents, encoding="utf-8")
        merged = subprocess.run(["git", "merge-file", "--stdout", *files], capture_output=True)
    if merged.returncode == 0:
        (Path(checkout) / path).write_bytes(merged.stdout)
        git(checkout, "add", "--", path)
        print(f"kept fork Cargo sources in {path}")
    elif merged.stderr:
        raise ValueError(merged.stderr.decode(errors="replace").strip())


def protect(repo, checkout, upstream, resolve):
    base = git(checkout, "merge-base", "HEAD", upstream).strip()
    trees = ("HEAD", base, upstream)
    locks = [read(checkout, tree, LOCK) for tree in trees]
    parsed_locks = [tomllib.loads(lock) for lock in locks]
    unresolved = set(git(checkout, "diff", "--name-only", "--diff-filter=U").splitlines()) if resolve else set()
    for path, name in DEPENDENCIES[repo].items():
        texts = [read(checkout, tree, path) for tree in trees]
        ours, old, new = [dependency(text, name) for text in texts]
        fork_url = f"https://github.com/xenking/{name}.git"
        if not isinstance(ours, dict) or ours.get("git") != fork_url:
            continue

        old_rev = revision(old, parsed_locks[1])
        new_rev = revision(new, parsed_locks[2])
        if isinstance(new, dict) and "git" in new:
            if (new_rev != old_rev or git_selector(new) != git_selector(old)) and (
                    not new_rev or ours.get("rev") != new_rev):
                selector = git_selector(new)
                pin = "=".join(selector) if selector else "unqualified Git HEAD"
                # Report both the declared pin and the resolved commit, if available.
                resolved = f" ({new_rev})" if new_rev else ""
                raise ValueError(f"{path}: upstream changed {name} to {pin}{resolved}; "
                                 f"update {fork_url} and pin that revision on the fork before merging")
            upstream_url = f"https://github.com/1jehuang/{name}"
            if new["git"].removesuffix(".git") not in (upstream_url, fork_url.removesuffix(".git")):
                raise ValueError(f"{path}: upstream changed {name} source to {new['git']}; reconcile the fork source")
        elif old_rev:
            raise ValueError(f"{path}: upstream removed the {name} Git pin; reconcile the fork source")

        if path not in unresolved and LOCK not in unresolved:
            continue
        for index, (dep, rev) in enumerate(((old, old_rev), (new, new_rev)), start=1):
            if not isinstance(dep, dict) or "git" not in dep or not rev or dep["git"] == fork_url:
                continue
            if path in unresolved:
                texts[index] = project_manifest(texts[index], name, dep, fork_url, rev)
            if LOCK in unresolved:
                locks[index] = locks[index].replace(source_prefix(dep), source_prefix({"git": fork_url, "rev": rev}))
        if path in unresolved:
            merge_projected(checkout, path, *texts)

    if LOCK in unresolved:
        merge_projected(checkout, LOCK, *locks)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("repo", choices=DEPENDENCIES)
    parser.add_argument("checkout")
    parser.add_argument("upstream")
    parser.add_argument("--resolve", action="store_true")
    args = parser.parse_args()
    try:
        protect(args.repo, args.checkout, args.upstream, args.resolve)
    except (ValueError, OSError, subprocess.CalledProcessError) as exc:
        print(f"fork-cargo-sources: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
