#!/usr/bin/env python3
"""Reserve shared filesystem headroom and host capacity for managed local builds."""

import argparse
from collections import namedtuple
from contextlib import ExitStack, contextmanager
import errno
import fcntl
import hashlib
import json
import math
import os
from pathlib import Path
import plistlib
import re
import shutil
import signal
import stat
import subprocess
import sys
import time
import uuid

GIB = 1024**3
DEFAULT_POLICY = {
    "floor": 24 * GIB,
    "dev": 16 * GIB,
    "release": 24 * GIB,
    "desktop": 24 * GIB,
    "checkout": 2 * GIB,
    "aux_floor": GIB,
    "aux": 2 * GIB,
    "agent_floor": 12 * GIB,
    "check_warm": 2 * GIB,
    "check_cold": 3 * GIB,
    "test_warm": 3 * GIB,
    "test_cold": 9 * GIB,
    "selfdev_warm": 3 * GIB,
    "selfdev_cold": 11 * GIB,
    "build_warm": 4 * GIB,
    "build_cold": 16 * GIB,
    "max_load_1m": 20,
    "min_available_memory": 4 * GIB,
    "max_heavy_jobs": 2,
}
BUILD_ACTIONS = {"build", "b", "check", "c", "clippy", "test", "t", "bench", "run", "r",
                 "doc", "rustc", "rustdoc", "fix", "zigbuild"}
LEASE_FD = "JCODE_BUILD_LEASE_FD"
SLOT_IDLE_SECONDS = 30 * 60
WORKTREE_IDLE_SECONDS = 24 * 3600
VERIFY_IDLE_SECONDS = 24 * 3600
WARN_FREE = 80 * GIB
LEASE_WAIT_SECONDS = 240
Artifact = namedtuple("Artifact", "kind path scope")
TARGET_NAME = re.compile(r"target(?:[-_.][\w.-]+)?\Z")
VERIFY_NAME = re.compile(r"(?:vw|jwr|jv(?:-native)?|j-smoke(?:-version)?)-[a-z0-9_]{8}\Z")
VERIFY_MARKER = ".jcode-verify-disposable"


class Blocked(Exception):
    pass


class HostBusy(Blocked):
    """Transient host pressure that disk reclamation cannot address."""


class Short(Blocked):
    """Free space is below the request. Reclaiming build litter may fix it."""

    def __init__(self, message, free, needed, paths, solo_needed):
        super().__init__(message)
        self.free, self.needed = free, needed
        self.paths = paths
        self.waitable = free >= solo_needed
        self.wait_timeout = None


def gib(size):
    return f"{size / GIB:.2f} GiB"


def available(paths):
    return min(info.f_bavail * info.f_frsize for info in map(os.statvfs, set(paths)))


def host_resources():
    load = os.getloadavg()[0]
    if not math.isfinite(load) or load < 0:
        raise Blocked("could not measure host load average")
    if sys.platform == "darwin":
        stats = bounded_output(["/usr/bin/vm_stat"])
        page_size, = re.findall(rb"page size of (\d+) bytes", stats)
        free, = re.findall(rb"^Pages free:\s+(\d+)\.", stats, re.M)
        file_backed, = re.findall(rb"^File-backed pages:\s+(\d+)\.", stats, re.M)
        purgeable, = re.findall(rb"^Pages purgeable:\s+(\d+)\.", stats, re.M)
        # File-backed pages already include speculative reads. Inactive pages
        # also include anonymous memory, which may need to be compressed or swapped.
        memory = (int(free) + int(file_backed) + int(purgeable)) * int(page_size)
    elif sys.platform == "linux":
        stats = Path("/proc/meminfo").read_bytes()
        available_kib, = re.findall(rb"^MemAvailable:\s+(\d+) kB$", stats, re.M)
        memory = int(available_kib) * 1024
    else:
        raise Blocked(f"could not measure available memory on {sys.platform}")
    return load, memory


def directories(path):
    if not path.is_dir() or path.is_symlink():
        return []
    return sorted(child for child in path.iterdir() if not child.is_symlink() and child.is_dir())


def worktree_targets(home):
    for outer in directories(home / ".jcode" / "wt"):
        for root in (outer, *directories(outer)):
            if (root / ".git").exists():
                for path in directories(root):
                    if TARGET_NAME.fullmatch(path.name):
                        yield Artifact("worktree-target", path, root)


def temp_roots():
    return {Path("/tmp").resolve(), Path(os.environ.get("TMPDIR") or "/tmp").resolve()}


def verify_temps(roots):
    for root in sorted(roots):
        for path in directories(root):
            if path.name.startswith(("vw-", "jwr-", "jv-", "j-smoke-")):
                yield Artifact("verify-temp", path, path)


def slot_dirs(target):
    return (slot for slot in directories(target / "justrust-slots")
            if re.fullmatch(r"0|[1-9][0-9]*", slot.name))


def shared_build_root(home):
    return Path(os.environ.get("JCODE_HOME") or home / ".jcode").resolve() / "shared-build"


def checkout_targets(shared):
    for namespace in directories(shared / "checkouts"):
        target = namespace / "target"
        if re.fullmatch(r"[0-9a-f]{64}", namespace.name) and target.is_dir() and target.resolve() == target:
            yield target


def checkout_outputs(target):
    for child in directories(target):
        if child.name == "justrust-slots":
            continue
        for profile in (child, *directories(child)):
            marker = profile / ".cargo-lock"
            if marker.is_file() and not marker.is_symlink():
                yield Artifact("checkout-output", profile, target)


def within(path, root):
    return path == root or root in path.parents


def git_output(root, *args):
    result = subprocess.run(["git", "-C", str(root), *args], stdin=subprocess.DEVNULL,
                            capture_output=True, text=True, timeout=5, check=False,
                            env={k: v for k, v in os.environ.items() if not k.startswith("GIT_")})
    return result.stdout.strip() if result.returncode == 0 else None


def process_files():
    result = subprocess.run(["lsof", "-nP", "-a", "-u", str(os.getuid()), "-F0pcn"],
                            stdin=subprocess.DEVNULL, capture_output=True, timeout=15, check=False)
    if result.returncode != 0 or result.stderr:
        raise Blocked("could not inventory process files with lsof")
    pid, command = 0, ""
    for field in result.stdout.split(b"\0"):
        field = field.lstrip(b"\n")
        if field.startswith(b"p"):
            pid, command = int(field[1:]), ""
        elif field.startswith(b"c"):
            command = os.fsdecode(field[1:])
        elif field.startswith(b"n/") and pid != os.getpid():
            name = os.fsdecode(field[1:]).removesuffix(" (deleted)")
            if sys.platform == "darwin" and name.startswith(("/tmp/", "/var/")):
                name = "/private" + name
            yield Path(name), pid, command


def tree_stats(path):
    root = path.lstat()
    newest = 0
    size = 0
    seen = set()
    stack = [(path, root)]
    while stack:
        child, info = stack.pop()
        if info.st_dev != root.st_dev:
            continue
        newest = max(newest, info.st_mtime, info.st_ctime)
        if info.st_nlink <= 1 or info.st_ino not in seen:
            size += info.st_blocks * 512
            if info.st_nlink > 1:
                seen.add(info.st_ino)
        if stat.S_ISDIR(info.st_mode):
            with os.scandir(child) as entries:
                for entry in entries:
                    try:
                        stack.append((entry.path, entry.stat(follow_symlinks=False)))
                    except FileNotFoundError:
                        continue
    return size, newest


def inventory(home, roots):
    shared = shared_build_root(home)
    legacy = shared / "target"
    namespaced = list(checkout_targets(shared))
    items = [*worktree_targets(home), *verify_temps(roots)]
    items.extend(Artifact("shared-output", path, path) for path in directories(legacy)
                 if path.name != "justrust-slots")
    items.extend(item for target in namespaced for item in checkout_outputs(target))
    items.extend(Artifact("justrust-slot", path, path)
                 for target in (legacy, *namespaced) for path in slot_dirs(target))
    items.extend(Artifact("scratch", path, path) for path in directories(home / ".jcode" / "scratch"))
    prs = {}
    users = {item.scope: set() for item in items}
    try:
        for name, pid, cmd in process_files():
            for ancestor in (name, *name.parents):
                if ancestor in users:
                    users[ancestor].add((pid, cmd))
    except (Blocked, OSError, subprocess.SubprocessError) as error:
        print(f"disk inventory: {error}", file=sys.stderr)
        users = None
    rows = []
    for kind, path, scope in items:
        try:
            size, newest = tree_stats(path)
        except OSError as error:
            print(f"disk inventory: {path}: {error}", file=sys.stderr)
            continue
        processes = None if users is None else sorted(users[scope])
        branch = pr = "-"
        if kind == "worktree-target":
            branch = git_output(scope, "symbolic-ref", "--quiet", "--short", "HEAD") or "detached"
            remote = git_output(scope, "remote", "get-url", "origin") or ""
            repo = re.fullmatch(r"(?:git@github\.com:|https://github\.com/)([\w.-]+/[\w.-]+)",
                                remote.removesuffix(".git"))
            pr = "unknown"
            if repo:
                slug = repo[1]
                if slug not in prs:
                    try:
                        output = bounded_output(["gh", "pr", "list", "-R", slug, "--limit", "500",
                                                 "--json", "headRefName,number,isCrossRepository"])
                        prs[slug] = {entry["headRefName"]: entry["number"] for entry in json.loads(output)
                                     if not entry["isCrossRepository"]}
                    except (Blocked, OSError, ValueError, subprocess.SubprocessError):
                        prs[slug] = None
                if prs[slug] is not None:
                    pr = str(prs[slug].get(branch, "-"))
        rows.append((size, newest, kind, path, branch, pr, processes))
    print("allocated\tidle\tkind\tbranch\topen PR\tprocesses (snapshot)\tpath")
    for size, newest, kind, path, branch, pr, processes in sorted(rows, reverse=True):
        live = ("unknown" if processes is None else ",".join(f"{pid}:{cmd}" for pid, cmd in processes)) or "-"
        print(f"{gib(size)}\t{max(0, time.time() - newest) / 3600:.1f}h\t{kind}\t{branch}\t{pr}\t{live}\t{path}")


def external_reclaim(argv, short):
    env = {**os.environ, "JCODE_BUILD_FREE_GIB": str(short.free // GIB),
           "JCODE_BUILD_NEEDED_GIB": str(-(-short.needed // GIB))}
    try:
        result = subprocess.run(argv, env=env, stdin=subprocess.DEVNULL,
                                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                timeout=int(os.environ.get("JCODE_BUILD_RECLAIM_TIMEOUT", "900")),
                                check=False)
        return f"custom collector exit {result.returncode}"
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        return f"custom collector failed: {error}"


def artifact_inventory(path, cutoff, locks, *, protect_source=False):
    root = path.lstat()
    if not stat.S_ISDIR(root.st_mode) or root.st_uid != os.getuid() or path.resolve() != path:
        raise Blocked("not an owned, non-symlink artifact directory")
    if root.st_dev != path.parent.stat().st_dev or os.path.ismount(path):
        raise Blocked("artifact directory is a filesystem mount")
    stack = [path]
    size = 0
    while stack:
        path = stack.pop()
        info = path.lstat()
        if info.st_dev != root.st_dev or max(info.st_mtime, info.st_ctime) >= cutoff:
            raise Blocked("recent write or nested filesystem")
        if protect_source and path.name in {".git", "Cargo.toml", "justrust-slots"}:
            raise Blocked(f"contains protected {path.name}")
        size += info.st_blocks * 512
        if stat.S_ISDIR(info.st_mode):
            stack.extend(path.iterdir())
        elif path.name in {".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"}:
            lock = locks.enter_context(os.fdopen(file_fd(path, os.O_RDWR), "rb"))
            if not flock_now(lock.fileno()):
                raise Blocked("live Cargo lock")
    return size, root


def remove_artifact(path, expected):
    if path.resolve() != path or not shutil.rmtree.avoids_symlink_attacks:
        raise Blocked("safe recursive removal is unavailable")
    current = path.lstat()
    if not os.path.samestat(current, expected) or current.st_ctime_ns != expected.st_ctime_ns:
        raise Blocked("artifact directory changed after inspection")
    shutil.rmtree(path)


def open_by_other_process(slot):
    result = subprocess.run(["lsof", "-nP", "-Fp", "+D", str(slot), str(slot.with_suffix(".lock"))],
                            stdin=subprocess.DEVNULL, capture_output=True, timeout=10, check=False)
    if result.returncode not in (0, 1) or result.stderr:
        raise Blocked("could not verify open files")
    return any(line.startswith(b"p") and line[1:] != str(os.getpid()).encode()
               for line in result.stdout.splitlines())


def reclaim_slot(slot, cutoff, dry_run):
    def sidecar(suffix):
        return slot.with_suffix(suffix)

    with ExitStack() as locks:
        lock = locks.enter_context(os.fdopen(file_fd(sidecar(".lock"), os.O_RDWR), "rb"))
        if not flock_now(lock.fileno()):
            raise Blocked("live justrust lock")
        with os.fdopen(file_fd(sidecar(".json"), os.O_RDONLY), "rb") as meta:
            record = json.load(meta)
            last = record["last_used"]
            if (not isinstance(record["owner"], str) or not math.isfinite(last) or last <= 0
                    or max(last, os.fstat(meta.fileno()).st_mtime,
                           os.fstat(meta.fileno()).st_ctime) >= cutoff):
                raise Blocked("recent or unrecognized slot metadata")
        size, identity = artifact_inventory(slot, cutoff, locks, protect_source=True)
        if open_by_other_process(slot):
            raise Blocked("files held by a live process")
        if process := live_user(slot):
            raise Blocked(f"used by {process}")
        if not dry_run:
            remove_artifact(slot, identity)
            for suffix in (".json", ".req", ".run"):
                sidecar(suffix).unlink(missing_ok=True)
        return size


def live_user(scope):
    for path, pid, cmd in process_files():
        if within(path, scope):
            return f"{cmd} (pid {pid})"
    if sys.platform.startswith("linux"):
        return linux_build_user(scope)
    matches = re.compile(re.escape(str(scope).replace("/private/tmp/", "/tmp/")) + r"(?:/|\s|['\"]|$)")
    ps = bounded_output(["ps", "-axww", "-o", "pid=,args="])
    builders = {}
    for line in os.fsdecode(ps).splitlines():
        words = line.strip().split(maxsplit=2)
        if len(words) >= 2 and any(Path(words[1]).name.startswith(tool)
                                  for tool in ("cargo", "rustc", "justrust")):
            builders[words[0]] = words[1]
            if len(words) == 3 and matches.search(words[2].replace("/private/tmp/", "/tmp/")):
                return f"{words[1]} (pid {words[0]})"
    if not builders:
        return None
    # Never emit this output. Only matched process identities leave this probe.
    result = subprocess.run(["ps", "eww", "-p", ",".join(builders), "-o", "pid=,args="],
                            stdin=subprocess.DEVNULL, capture_output=True, timeout=5, check=False)
    if result.stderr or result.returncode not in (0, 1):
        raise Blocked("could not verify build process environment")
    for line in os.fsdecode(result.stdout).splitlines():
        words = line.strip().split(maxsplit=1)
        if len(words) != 2 or words[0] not in builders:
            continue
        for value in re.split(r"\s(?:CARGO_TARGET_DIR|CARGO_BUILD_TARGET_DIR|CARGO_BUILD_BUILD_DIR)=", words[1])[1:]:
            if matches.match(value.replace("/private/tmp/", "/tmp/")):
                return f"{builders[words[0]]} (pid {words[0]})"
    return None


def linux_build_user(scope):
    variables = {b"CARGO_TARGET_DIR", b"CARGO_BUILD_TARGET_DIR", b"CARGO_BUILD_BUILD_DIR"}
    for proc in Path("/proc").iterdir():
        if not proc.name.isdecimal():
            continue
        try:
            if proc.stat().st_uid != os.getuid():
                continue
            argv = (proc / "cmdline").read_bytes().rstrip(b"\0").split(b"\0")
            name = Path(os.fsdecode(argv[0])).name
            if not name.startswith(("cargo", "rustc", "justrust")):
                continue
            environment = (proc / "environ").read_bytes()
            if not environment:
                raise Blocked("could not verify build process environment")
            cwd = (proc / "cwd").resolve(strict=True)
            candidates = [value for item in environment.split(b"\0")
                          for key, _, value in (item.partition(b"="),) if key in variables]
            candidates.extend(arg.split(b"=", 1)[-1] for arg in argv[1:] if b"/" in arg)
            for value in candidates:
                if value and within((cwd / os.fsdecode(value)).resolve(), scope):
                    return f"{name} (pid {proc.name})"
        except (FileNotFoundError, ProcessLookupError):
            continue
        except PermissionError as error:
            raise Blocked("could not verify build process environment") from error
    return None


def worktree_reclaim_reason(path, scope, now):
    if git_output(scope, "rev-parse", "--show-toplevel") != str(scope):
        raise Blocked("not a recognized worktree root")
    marker = path / ".rustc_info.json"
    if not marker.is_file() or marker.is_symlink():
        raise Blocked("missing Cargo output marker")
    if git_output(scope, "ls-files", "--cached", "--others", "--exclude-standard", "--", path.name) != "":
        raise Blocked("target contains tracked or unignored files, or Git check failed")
    for child in path.iterdir():
        if child.name in {".rustc_info.json", ".rustdoc_fingerprint.json", "CACHEDIR.TAG",
                          "debug", "release", "release-lto", "selfdev", "doc", "tmp", "justrust-slots"}:
            continue
        if not child.is_symlink() and child.is_dir() and (
                (child / ".cargo-lock").is_file() or any((profile / ".cargo-lock").is_file()
                                                        for profile in directories(child))):
            continue
        raise Blocked(f"unrecognized Cargo output entry: {child.name}")
    default = git_output(scope, "symbolic-ref", "--quiet", "refs/remotes/origin/HEAD")
    head = git_output(scope, "rev-parse", "HEAD")
    if default and head and git_output(scope, "merge-base", head, default) == head:
        return f"HEAD is merged into {default.removeprefix('refs/remotes/')}", float("inf")
    if git_output(scope, "--no-optional-locks", "status", "--porcelain") != "":
        raise Blocked("unmerged worktree is not clean")
    cutoff = now - WORKTREE_IDLE_SECONDS
    head_log = git_output(scope, "rev-parse", "--git-path", "logs/HEAD")
    if not head_log or max(scope.stat().st_mtime, (scope / head_log).stat().st_mtime) >= cutoff:
        raise Blocked("worktree has recent activity or no HEAD log")
    return "worktree and output idle for at least 24h", cutoff


@contextmanager
def artifact_guard(state, scope, dry_run):
    lock = state / "lock"
    if dry_run and not lock.exists():
        yield
        return
    flags = os.O_RDONLY if dry_run else os.O_RDWR | os.O_CREAT
    with os.fdopen(file_fd(lock, flags), "rb") as gate:
        if not flock_now(gate.fileno()):
            raise Blocked("another build admission transaction is active")
        for path in state.glob("lease-*.json"):
            with os.fdopen(file_fd(path, os.O_RDONLY), "rb") as lease:
                if flock_now(lease.fileno()):
                    continue
                targets = lease_from(lease.fileno()).get("targets")
                if not isinstance(targets, list) or not all(isinstance(p, str) for p in targets):
                    raise Blocked("active build lease has no target identity")
                if any(within(Path(p), scope) or within(scope, Path(p)) for p in targets):
                    raise Blocked("an active build lease covers this directory")
        yield


def reclaim_artifact(item, now, dry_run, state):
    kind, path, scope = item
    if kind == "worktree-target":
        reason, cutoff = worktree_reclaim_reason(path, scope, now)
    elif kind == "checkout-output":
        reason, cutoff = "managed Cargo profile idle for at least 24h", now - WORKTREE_IDLE_SECONDS
    elif kind == "legacy-verify-output":
        reason = "legacy verify runtime idle for at least 24h (fixture checkout preserved)"
        cutoff = now - VERIFY_IDLE_SECONDS
    else:
        marker = path / VERIFY_MARKER
        owner = path / "owner"
        marked = (marker.is_file() and not marker.is_symlink() and marker.stat().st_size == 16
                  and marker.read_bytes() == b"jcode-verify-v1\n")
        legacy = (path.name.startswith("jv-") and (path / "workspace").is_dir()
                  and (path / "jcode").is_file() and owner.is_file() and not owner.is_symlink()
                  and owner.stat().st_size == 32 and re.fullmatch(rb"[0-9a-f]{32}", owner.read_bytes()))
        if not VERIFY_NAME.fullmatch(path.name) or not (marked or legacy) or path.stat().st_mode & 0o077:
            raise Blocked("not a marked, private verify directory")
        reason, cutoff = "owned verify scratch idle for at least 24h", now - VERIFY_IDLE_SECONDS
    with ExitStack() as locks:
        size, identity = artifact_inventory(path, cutoff, locks, protect_source=True)
        with artifact_guard(state, scope, dry_run):
            if process := live_user(scope):
                raise Blocked(f"used by {process}")
            if not dry_run:
                remove_artifact(path, identity)
    return size, reason


def verify_candidates(roots):
    for item in verify_temps(roots):
        path = item.path
        if (re.fullmatch(r"vw-[a-z0-9_]{8}", path.name) and path.stat().st_uid == os.getuid()
                and not path.stat().st_mode & 0o077 and (path / "repo/.git").is_dir()
                and (path / "runtime/jcode").is_file() and (path / "runtime/data").is_dir()
                and (path / "ctl").is_dir()):
            for child in directories(path):
                if child.name in {"runtime", "tmp", "oshome"}:
                    yield Artifact("legacy-verify-output", child, path)
        else:
            yield item


def collect(home, roots, targets, devices, stop, now, dry_run):
    state = home / ".local/state/jcode/build-admission"
    if not dry_run:
        prepare_state(state)
    shared = shared_build_root(home)
    namespaced = list(checkout_targets(shared))
    worktrees = list(worktree_targets(home))
    slot_targets = {shared / "target", *namespaced, *targets, *(item.path for item in worktrees)}
    slots = [Artifact("justrust-slot", slot, slot) for target in sorted(slot_targets)
             if target.resolve() == target for slot in slot_dirs(target)]
    notes = []
    outputs = (item for target in namespaced for item in checkout_outputs(target))
    for item in [*slots, *worktrees, *outputs, *verify_candidates(roots)]:
        try:
            if devices is not None and item.path.stat().st_dev not in devices:
                continue
            if item.kind == "justrust-slot":
                if item.path.stat().st_dev != item.path.parent.parent.stat().st_dev:
                    raise Blocked("slot is on a nested filesystem")
                size = reclaim_slot(item.path, now - SLOT_IDLE_SECONDS, dry_run)
                reason = "managed slot idle for at least 30m"
            else:
                if item.path in targets or (item.kind == "checkout-output" and item.scope in targets):
                    raise Blocked("target requested by this build")
                size, reason = reclaim_artifact(item, now, dry_run, state)
        except (Blocked, OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as error:
            notes.append(f"kept {item.path} ({error})")
            continue
        action = "would remove" if dry_run else "removed"
        notes.append(f"{action} {item.path} ({reason}; ~{gib(size)} allocated, before reflinks)")
        if not dry_run and stop():
            break
    return notes or ["no eligible build artifacts on the short filesystem"]


def reclaim(short, targets, free_space, now, dry_run, roots):
    configured = os.environ.get("JCODE_BUILD_RECLAIM")
    if configured == "":
        return ["disabled"]
    if configured:
        return ["custom collector not run in dry-run" if dry_run else external_reclaim([configured], short)]
    devices = {Path(path).stat().st_dev for path in short.paths.values()}
    return collect(Path.home(), roots, {Path(path).resolve() for path in targets}, devices,
                   lambda: free_space(short.paths.values()) >= short.needed, now(), dry_run)


def reclaim_command(argv, free_space, now, roots):
    parser = argparse.ArgumentParser(prog="build-admission.py --reclaim")
    parser.add_argument("--apply", action="store_true", help="remove eligible artifacts; default is preview")
    parser.add_argument("--need-free-gib", type=int, help="stop once each requested path has this much free space")
    parser.add_argument("--path", type=Path, action="append", default=[], help="restrict to this filesystem")
    args = parser.parse_args(argv)
    paths = {str(path): existing(path) for path in args.path or [Path.home()]}
    try:
        free = free_space(paths.values())
        if args.need_free_gib is None:
            devices = {path.stat().st_dev for path in paths.values()} if args.path else None
            notes = collect(Path.home(), roots, set(), devices, lambda: False, now(), not args.apply)
        else:
            needed = args.need_free_gib * GIB
            if free >= needed:
                print(f"disk reclaim: {gib(free)} free; no reclaim needed")
                return 0
            short_paths = {key: path for key, path in paths.items() if free_space([path]) < needed}
            if not short_paths:
                return 0
            short = Short("explicit headroom request", free, needed, short_paths, needed)
            notes = reclaim(short, args.path, free_space, now, not args.apply, roots)
        for note in notes:
            print(f"disk reclaim: {note}", flush=True)
        return 0
    except (Blocked, OSError, ValueError, subprocess.SubprocessError) as error:
        print(f"disk reclaim: {error}", file=sys.stderr)
        return 75


def dependency_cache_path(home):
    if path := os.environ.get("JUSTRUST_DEPCACHE_DIR"):
        return existing(path)
    cache = Path(os.environ.get("JUSTRUST_HOME") or home / ".justrust") / "cache"
    namespace = os.environ.get("JUSTRUST_DEPCACHE_NAMESPACE", "")
    if re.fullmatch(r"[\w-]{1,64}", namespace, flags=re.ASCII):
        cache = cache / "ns" / namespace
    return existing(cache / "depcache")


def dependency_cache_cap(free):
    # justrust interprets 0 as unlimited, not disabled.
    return max(GIB, min(150 * GIB, free // 4))


def usage(paths):
    roots = [path for path in paths if path.is_dir()]
    candidates = []
    for path in roots:
        children = [path / name for name in ("debug", "release", "selfdev", "justrust-slots")]
        candidates.extend([child for child in children if child.is_dir() and not child.is_symlink()] or [path])
    if not candidates:
        return "no existing build output at " + (", ".join(map(str, paths)) or "the requested paths")
    try:
        result = subprocess.run(["/usr/bin/du", "-skx", *map(str, candidates)], check=True,
                                stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=5)
        sizes = [(int(kb) * 1024, path) for kb, path in
                 (line.split("\t", 1) for line in result.stdout.splitlines())]
        return ", ".join(f"{path} {gib(size)}" for size, path in sorted(sizes, reverse=True))
    except (OSError, ValueError, subprocess.SubprocessError):
        return "size probe unavailable for " + ", ".join(map(str, candidates))


def bounded_output(argv, env=None):
    result = subprocess.run(argv, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                            stdin=subprocess.DEVNULL, timeout=10, check=False)
    if result.returncode:
        detail = result.stderr.decode(errors="replace").strip()
        raise Blocked(f"{argv[0]} could not resolve build storage: {detail or result.returncode}")
    return result.stdout


def existing(path):
    path = Path(path).resolve()
    while True:
        try:
            path.stat()
            return path
        except FileNotFoundError:
            path = path.parent


def pool_key(path, devices, state, mount_session, dry_run):
    device = path.stat().st_dev
    if device not in devices:
        key = f"device:{device}"
        if mount_session:
            cache = state / f"pool-{device}.json"
            try:
                saved_session, saved_key = json.loads(cache.read_text())
                if saved_session == mount_session and re.fullmatch(r"apfs:disk\d+|device:\d+", saved_key):
                    devices[device] = saved_key
                    return saved_key
            except (OSError, TypeError, ValueError):
                pass
            source = bounded_output(["/bin/df", "-P", str(path)]).splitlines()[1].split()[0]
            if source.startswith(b"/dev/disk"):
                info = plistlib.loads(bounded_output(["/usr/sbin/diskutil", "info", "-plist",
                                                      os.fsdecode(source)]))
                if info.get("FilesystemType") == "apfs":
                    key = "apfs:" + info["APFSContainerReference"]
            if not dry_run:
                tmp = state / f".pool-{uuid.uuid4()}.tmp"
                try:
                    with os.fdopen(file_fd(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL), "w") as fh:
                        json.dump([mount_session, key], fh)
                    tmp.replace(cache)
                finally:
                    tmp.unlink(missing_ok=True)
        devices[device] = key
    return devices[device]


def cargo_action(args):
    iterator = iter(args)
    for arg in iterator:
        if arg == "--":
            break
        if arg in {"--config", "--color", "-Z", "-C"}:
            next(iterator, None)
        elif not arg.startswith(("-", "+")):
            return arg
    return None


NAMED_TARGETS = {"--bin": "bin", "--test": "integration-test", "--bench": "bench", "--example": "example"}
TARGET_GROUPS = {"--lib": "lib", "--bins": "bin", "--examples": "example", "--benches": "bench"}
GROUP_TARGETS = {*TARGET_GROUPS, "--tests", "--all-targets", "--doc"}
LIB_TARGETS = {"lib", "rlib", "dylib", "cdylib", "staticlib", "proc-macro"}
VALUE_OPTIONS = {"--package", "-p", "--profile", "--target", "--manifest-path", "--target-dir",
                 "--jobs", "-j", "--color", "--message-format", *NAMED_TARGETS}
SWITCH_OPTIONS = {"--release", "-r", "--no-run", "--no-fail-fast", "--locked", "--offline", "--frozen",
                  "--keep-going", "--quiet", "-q", "--verbose", "-v", "-vv", "--timings", *GROUP_TARGETS}


def agent_budget(args, target_dir, build_dir, metadata):
    action = cargo_action(args)
    profile = "release" if action in {"bench", "zigbuild"} else "debug"
    packages, targets = [], []
    selectors, manifest = [], None
    selective = action in {"build", "b", "check", "c", "clippy", "test", "t"}
    seen_action = False
    it = iter(args)
    for arg in it:
        if arg == "--":
            break
        key, eq, value = arg.partition("=")
        if key in VALUE_OPTIONS:
            value = value if eq else next(it, "")
        elif key.startswith("-p") and not key.startswith("--"):
            key, value = "-p", key[2:]
        elif not seen_action and key == action:
            seen_action = True
            continue
        elif key in {"--config", "-Z", "--features", "-F"}:
            if not eq:
                next(it, None)
            selective = False
        elif key not in SWITCH_OPTIONS and (key.startswith("-") or action not in {"test", "t"}):
            selective = False
        if key in {"--package", "-p"}:
            packages.append(value)
        elif key == "--profile":
            profile = {"dev": "debug", "test": "debug", "bench": "release"}.get(value, value)
        elif key in {"--release", "-r"}:
            profile = "release"
        elif key == "--target":
            targets.append(value)
        elif key in NAMED_TARGETS or key in GROUP_TARGETS:
            selectors.append((key, value))
        elif key == "--manifest-path":
            manifest = value
    if profile in {"release", "release-lto"} or action in {"bench", "zigbuild"}:
        return "release", None
    if action in {"check", "c", "clippy"}:
        workload = "check"
    elif action in {"test", "t", "nextest"}:
        workload = "test"
    elif profile == "selfdev":
        workload = "selfdev"
    else:
        workload = "build"
    if not targets and os.environ.get("CARGO_BUILD_TARGET"):
        targets.append(os.environ["CARGO_BUILD_TARGET"])
    if (not selective or not packages or len(targets) > 1
            or not all(re.fullmatch(r"[\w-]+", part) for part in [profile, *targets, *packages])):
        return f"{workload}_cold", None
    profile_dir = Path(build_dir).joinpath(*targets, profile)
    units = requested_units(metadata, set(packages), selectors, workload)
    if not units:
        return f"{workload}_cold", None
    files = []
    for package, kind, name, harness in sorted(units):
        units_for_target = completed_units(profile_dir, package, kind, name, harness,
                                           require_codegen=workload != "check")
        if not units_for_target:
            return f"{workload}_cold", []
        files.extend(units_for_target)
    if workload == "selfdev":
        binaries = {name for _, kind, name, harness in units if kind == "bin" and not harness}
        if not binaries or not all(selfdev_depfile_matches(
            Path(target_dir).joinpath(*targets, profile, name + ".d"), manifest
        ) for name in binaries):
            return f"{workload}_cold", []
    return f"{workload}_warm", files


def requested_units(metadata, packages, selectors, workload):
    if not metadata:
        return None
    units = set()
    members = set(metadata.get("workspace_members", ()))
    catalog = [p for p in metadata.get("packages", ()) if p["id"] in members and p["name"] in packages]
    if len(catalog) != len(packages) or {p["name"] for p in catalog} != packages:
        return None
    for package in catalog:
        package_units = package_target_units(package["targets"], selectors, workload)
        if not package_units:
            return None
        units.update((package["name"], *unit) for unit in package_units)
    return units


def package_target_units(targets, selectors, workload):
    # (Cargo fingerprint kind, target name, compiled with the test harness)
    entries = []
    for target in targets:
        kinds = set(target["kind"])
        if kinds == {"custom-build"}:
            continue
        if kinds and kinds <= LIB_TARGETS:
            kind = "lib"
        elif len(kinds) == 1 and next(iter(kinds)) in {"bin", "test", "bench", "example"}:
            kind = next(iter(kinds))
            if kind == "test":
                kind = "integration-test"
        else:
            return None
        name = target["name"]
        if not re.fullmatch(r"[\w-]+", name):
            return None
        entries.append((kind, name, target))
    identities = {(kind, name.replace("-", "_")) for kind, name, _ in entries}
    if len(identities) != len(entries):
        return None

    units = set()
    tests = workload == "test"
    # No selector on test also builds doctests and compile-only examples.
    # There is no reusable test executable for doctests.
    if not selectors:
        if tests and any(t.get("doctest", True) for k, _, t in entries if k == "lib"):
            return None
        selectors = [("--default", "")]
    for option, name in selectors:
        if option not in NAMED_TARGETS and name:
            return None
        if option in NAMED_TARGETS:
            matches = [(k, n, t) for k, n, t in entries if k == NAMED_TARGETS[option] and n == name]
        elif option == "--tests":
            matches = [(k, n, t) for k, n, t in entries if t.get("test") is True]
        elif option == "--default":
            matches = [(k, n, t) for k, n, t in entries
                       if (k in {"lib", "bin"} if not tests else (
                           k == "example" or t.get("test") is True and k != "bench"
                       ))]
        elif option == "--all-targets":
            matches = entries
        elif option == "--doc":
            return None
        else:
            matches = [(k, n, t) for k, n, t in entries if k == TARGET_GROUPS[option]]
        if not matches:
            return None
        for kind, name, target in matches:
            harness = (kind in {"integration-test", "bench"} or option == "--tests"
                       or option == "--all-targets" and kind in {"lib", "bin", "example"}
                       or tests and (option != "--default" or target.get("test") is True))
            units.add((kind, name, harness))
            if option == "--all-targets" and kind in {"lib", "bin", "example"}:
                units.add((kind, name, False))
    # Integration tests can execute any of the package's normally built bins.
    if any(k in {"integration-test", "bench"} for k, _, _ in units):
        units.update((k, n, False) for k, n, _ in entries if k in {"lib", "bin"})
    elif any(k != "lib" for k, _, _ in units):
        units.update((k, n, False) for k, n, _ in entries if k == "lib")
    return units


def selfdev_depfile_matches(depfile, manifest):
    # A shared target can contain a binary built by a different worktree.
    # Cargo's exported dep-info names the worktree that supplied the inputs.
    start = Path(manifest).resolve().parent if manifest else Path.cwd()
    root = next((path for path in (start, *start.parents) if (path / "Cargo.lock").is_file()), start)
    cargo_toml = os.fsencode(root / "Cargo.toml").replace(b" ", b"\\ ")
    try:
        with os.fdopen(file_fd(depfile, os.O_RDONLY), "rb") as stream:
            return (b" " + cargo_toml + b" ") in stream.readline(1024 * 1024).rstrip() + b" "
    except (Blocked, OSError):
        return False


def nonempty_file(path, executable=False):
    try:
        info = path.stat()
    except FileNotFoundError:
        return False
    return stat.S_ISREG(info.st_mode) and info.st_size > 0 and (not executable or info.st_mode & 0o111 != 0)


def codegen_artifact(profile, marker, package, stock, kind, name, harness):
    unit = marker.parent
    if stock:
        digest = unit.name[len(package) + 1:]
        output = profile / ("examples" if kind == "example" else "deps")
    else:
        digest = unit.parent.name
        output = unit.parent / "out"
    stems = [f"{part}-{digest}" for part in {name, name.replace('-', '_')}]
    if not stock and not harness:
        stems.extend([name, name.replace('-', '_')])
    if kind == "lib" and not harness:
        return any(nonempty_file(output / f"{prefix}{stem}{ext}") for stem in stems
                   for prefix, ext in (("lib", ".rlib"), ("lib", ".a"), ("lib", ".so"),
                                       ("lib", ".dylib"), ("", ".dll"), ("", ".lib")))
    return any(nonempty_file(output / stem, executable=True) or nonempty_file(output / (stem + ".exe"))
               for stem in stems)


def completed_units(profile, package, kind, name, harness, require_codegen):
    stock_name = re.compile(rf"{re.escape(package)}-[0-9a-f]{{16}}")
    prefix = ("test-" if harness else "") + kind + "-"
    result = set()
    for pattern in {prefix + name, prefix + name.replace('-', '_')}:
        # Both stock Cargo and current per-unit build-dir layout. A JSON
        # descriptor alone is not evidence that Cargo finished this unit.
        for layout in (f".fingerprint/{package}-*/{pattern}", f"build/{package}/*/fingerprint/{pattern}"):
            for path in profile.glob(layout):
                if path.name.endswith(".json"):
                    continue
                stock = path.parent.parent.name == ".fingerprint"
                if stock and not stock_name.fullmatch(path.parent.name):
                    continue
                if nonempty_file(path) and (not require_codegen or codegen_artifact(
                    profile, path, package, stock, kind, name, harness
                )):
                    result.add(path)
    return sorted(result)


def cargo_metadata(cargo, args):
    metadata_args, toolchain, override = [], [], None
    iterator = iter(args)
    for arg in iterator:
        key, equals, value = arg.partition("=")
        if arg == "--":
            break
        if key == "-C" or key.startswith("-C"):
            raise Blocked("Cargo -C changes the build directory; invoke from that directory instead")
        if arg.startswith("+") and arg == args[0]:
            toolchain = [arg]
        if key in {"--manifest-path", "--config", "--target-dir", "-Z"}:
            value = value if equals else next(iterator)
            if key == "--target-dir":
                override = str(Path(value).resolve())
            else:
                metadata_args.extend((key, value))
        elif arg.startswith("-Z"):
            metadata_args.append(arg)
    env = os.environ.copy()
    env["RUSTUP_AUTO_INSTALL"] = "0"
    if override:
        env["CARGO_TARGET_DIR"] = override
    metadata = json.loads(bounded_output([
        cargo, *toolchain, "metadata", "--offline", "--no-deps", "--format-version", "1",
        *metadata_args,
    ], env))
    return metadata


def cargo_storage(metadata):
    target = metadata["target_directory"]
    build = metadata.get("build_directory", target)
    if not Path(target).is_absolute() or not Path(build).is_absolute():
        raise Blocked("Cargo metadata did not give absolute target/build directories")
    return target, build


def optional_metadata(args):
    if not args:
        return None
    cargo = os.environ.get("JUSTRUST_REAL_CARGO", "cargo")
    if cargo_proxy(cargo):
        return None
    try:
        return cargo_metadata(cargo, args)
    except (Blocked, OSError, ValueError, StopIteration, subprocess.SubprocessError):
        return None


def native_system_cargo():
    selection = os.environ.get("JUSTRUST_TOOLCHAIN")
    if selection is not None:
        return selection.strip() in {"", "system", "off", "0", "none"}
    cwd = Path.cwd()
    if any((root / "justrust.toml").is_file() for root in (cwd, *cwd.parents)):
        return False
    home = Path(os.environ.get("JUSTRUST_HOME") or Path.home() / ".justrust")
    try:
        with os.scandir(home / "toolchains") as entries:
            return not any(entries)
    except FileNotFoundError:
        return True
    except OSError:
        return False


def warm_context(cargo, args, metadata, state, command):
    # Stable Cargo can list targets without compiling, but does not expose its
    # expected fingerprint/profile/dependency hashes. Reuse only the artifact
    # evidence of an already completed invocation in the same build context.
    if not metadata or not args or args[0].startswith("+"):
        return None
    cargo = shutil.which(cargo)
    if cargo is None or cargo_proxy(cargo):
        return None
    context_args = args[:args.index("--")] if "--" in args else args
    is_test = cargo_action(args) in {"test", "t"}
    if is_test:
        context_args = [arg for arg in context_args if arg not in {"--no-run", "--no-fail-fast"}]
    if any(arg == "--config" or arg.startswith(("--config=", "-Z"))
           for arg in context_args):
        return None
    env = {**os.environ, "RUSTUP_AUTO_INSTALL": "0"}
    cargo_home = Path(env.get("CARGO_HOME") or Path.home() / ".cargo").resolve()
    rustup_home = Path(env.get("RUSTUP_HOME") or Path.home() / ".rustup").resolve()
    cwd = Path.cwd()
    ancestors = (cwd, *cwd.parents)
    configs = {base / name for base in (cargo_home, *(p / ".cargo" for p in ancestors))
               for name in ("config", "config.toml")}
    rustup = {p / name for p in ancestors for name in ("rust-toolchain", "rust-toolchain.toml")}
    rustup.add(rustup_home / "settings.toml")
    try:
        workspace = Path(metadata["workspace_root"])
        lockfile = workspace / "Cargo.lock"
        manifests = {workspace / "Cargo.toml"}
        manifests.update(Path(p["manifest_path"]) for p in metadata["packages"])
        inputs = []
        for path in sorted(configs | rustup | manifests):
            try:
                with path.open("rb") as stream:
                    data = stream.read(1024 * 1024 + 1)
            except FileNotFoundError:
                continue
            if len(data) > 1024 * 1024:
                return None
            # Relative custom compilers/targets and nested config includes
            # could pick inputs we did not fingerprint. Do not guess their identity.
            if path in configs:
                try:
                    import tomllib
                    config = tomllib.loads(data.decode())
                except (ImportError, ValueError):
                    return None
                build = config.get("build", {})
                compiler_env_overrides = {"RUSTC", "RUSTC_WORKSPACE_WRAPPER", "CARGO_BUILD_TARGET", "RUSTUP_TOOLCHAIN"}
                if ("include" in config or {"rustc", "rustc-workspace-wrapper", "target"} & build.keys()
                        or compiler_env_overrides & config.get("env", {}).keys()):
                    return None
            inputs.append((str(path), hashlib.sha256(data).hexdigest()))
        compiler_env = {k: v for k, v in env.items() if k.startswith((
            "CARGO_", "RUST", "JUSTRUST_", "JCODE_PARALLEL_FRONTEND", "CC", "CXX", "CFLAGS", "LDFLAGS",
            "MACOSX_DEPLOYMENT_TARGET", "SDKROOT",
        )) and k not in {"CARGO_BUILD_JOBS", "CARGO_TERM_COLOR", "JUSTRUST_LOCAL_REASON",
                        "JUSTRUST_DEPCACHE_MAX"}}
        if any(compiler_env.get(k) for k in ("CARGO_BUILD_RUSTC", "RUSTC_WORKSPACE_WRAPPER",
                                             "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER")):
            return None
        executable = shutil.which(command[0])
        if executable is None:
            return None
        cargo_version = bounded_output([cargo, "-Vv"], env).decode()
        rustc = env.get("RUSTC") or "rustc"
        rustc_version = bounded_output([rustc, "-vV"], env).decode()
        if not cargo_version.startswith("cargo ") or not rustc_version.startswith("rustc "):
            return None
        tool_files = [Path(cargo).resolve(), Path(shutil.which(rustc) or rustc).resolve(),
                      Path(executable).resolve()]
        for name in ("RUSTC_WRAPPER", "CARGO_BUILD_RUSTC_WRAPPER"):
            if value := compiler_env.get(name):
                tool_files.append(Path(shutil.which(value) or value).resolve())
        if command[1:] == args:
            launch = []
        elif command[1:2] == ["__admitted-local"] and command[-len(args):] == args:
            launch = command[1:5]
        else:
            # Native callers can use a different argument protocol. The
            # executable still forms part of the proof, but don't try to split it.
            launch = ["native"]
        key = [str(cwd), warm_files(tool_files), cargo_version, rustc_version, env.get("PATH"),
               compiler_env, launch, context_args, inputs]
        digest = hashlib.sha256(json.dumps(key, sort_keys=True).encode()).hexdigest()
        try:
            with lockfile.open("rb") as stream:
                locked = stream.read(1024 * 1024 + 1)
            if len(locked) > 1024 * 1024:
                return None
            lock = hashlib.sha256(locked).hexdigest()
        except FileNotFoundError:
            lock = None
        return digest, lock
    except (OSError, ValueError, AttributeError, KeyError, TypeError, Blocked, subprocess.SubprocessError):
        return None


def warm_files(files):
    # Bind the receipt to the artifact identities, not just the words that
    # were built. A replaced fingerprint, even under the same name, is cold.
    result = []
    for path in files:
        info = path.stat()
        result.append([str(path), info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns])
    return result


def has_warm_receipt(receipt, files):
    try:
        with os.fdopen(file_fd(receipt, os.O_RDONLY), "rb") as stream:
            return json.loads(stream.read(256 * 1024)) == warm_files(files)
    except (OSError, ValueError, Blocked):
        return False


def supervise_build(command, finish):
    # Stay in Cargo's process group. Terminal signals reach both processes;
    # forward signals sent directly to the admission PID as well.
    child = subprocess.Popen(command, close_fds=False)

    def forward(signum, _):
        if child.poll() is None:
            try:
                child.send_signal(signum)
            except ProcessLookupError:
                pass

    for signum in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP, signal.SIGQUIT):
        signal.signal(signum, forward)
    code = child.wait()
    if code == 0:
        finish()
    if code < 0:
        if -code not in {signal.SIGKILL, signal.SIGSTOP}:
            signal.signal(-code, signal.SIG_DFL)
        os.kill(os.getpid(), -code)
        return 128 - code
    return code


def write_warm_receipt(receipt, files):
    if not files:
        return
    tmp = receipt.with_name(f".warm-{uuid.uuid4()}.tmp")
    try:
        data = json.dumps(warm_files(files)).encode()
        if len(data) > 256 * 1024:
            return
        with os.fdopen(file_fd(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL), "wb") as stream:
            stream.write(data)
        tmp.replace(receipt)
    except (OSError, Blocked):
        try:
            tmp.unlink(missing_ok=True)
        except OSError:
            pass


def expire_warm_receipts(state, now):
    cutoff = now - 7 * 86400
    for path in state.glob("warm-v1-*.json"):
        try:
            if path.lstat().st_mtime < cutoff:
                path.unlink()
        except OSError:
            pass


def warm_receipt(state, context):
    digest, lock = context
    return state / f"warm-v1-{digest}-{lock or 'no-lock'}.json"


def refresh_warm_receipt(context, cargo, cargo_args, metadata, state, command, paths, direct):
    try:
        if not direct and not native_system_cargo():
            return
        finished = warm_context(cargo, cargo_args, metadata, state, command)
        # A first successful Cargo invocation commonly creates Cargo.lock.
        if finished and finished[0] == context[0] and (context[1] is None or finished[1] == context[1]):
            _, files = agent_budget(cargo_args, paths[0], paths[-1], metadata)
            write_warm_receipt(warm_receipt(state, finished), files)
    except (OSError, TypeError, ValueError, KeyError):
        pass


def read_policy(state):
    try:
        overrides = json.loads((state / "policy.json").read_text())
    except FileNotFoundError:
        overrides = {}
    if not isinstance(overrides, dict) or any(
        key not in DEFAULT_POLICY or type(value) is not int or not 0 <= value < 2**63
        for key, value in overrides.items()
    ):
        raise Blocked(f"invalid thresholds in {state / 'policy.json'}")
    policy = {**DEFAULT_POLICY, **overrides}
    if policy["max_heavy_jobs"] < 1:
        raise Blocked("max_heavy_jobs must be positive")
    if value := os.environ.get("JCODE_BUILD_MIN_FREE_GIB"):
        minimum = int(value) * GIB
        if not 0 <= minimum < 2**63:
            raise Blocked("invalid JCODE_BUILD_MIN_FREE_GIB")
        for key in ("floor", "agent_floor", "aux_floor"):
            policy[key] = max(policy[key], minimum)
    return policy


def demands(paths, auxiliary, policy, kind, units, state, dry_run, agent=False):
    devices = {}
    result = {}
    mount_session = None
    if sys.platform == "darwin":
        # Refresh diskutil's container answer when this boot's mounts change.
        boot = bounded_output(["/usr/sbin/sysctl", "-n", "kern.boottime"])
        stable_boot = boot.split(b"}", 1)[0]
        mounts = bounded_output(["/sbin/mount"])
        mount_session = hashlib.sha256(stable_boot + mounts).hexdigest()
    for candidates, amount, floor in (
        (paths, policy[kind] * units, policy["agent_floor" if agent else "floor"]),
        (auxiliary, policy["aux"], policy["aux_floor"]),
    ):
        for path in candidates:
            ancestor = existing(path)
            pool = pool_key(ancestor, devices, state, mount_session, dry_run)
            demand = result.setdefault(pool, {"amount": 0, "floor": 0, "paths": {}})
            demand["amount"] = max(demand["amount"], amount)
            demand["floor"] = max(demand["floor"], floor)
            demand["paths"][str(Path(path).resolve())] = ancestor
    return result


def flock_now(fd):
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        return True
    except OSError as error:
        if error.errno not in (errno.EACCES, errno.EAGAIN, errno.EWOULDBLOCK):
            raise
        return False


def file_fd(path, flags):
    fd = os.open(path, flags | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600)
    if not stat.S_ISREG(os.fstat(fd).st_mode):
        os.close(fd)
        raise Blocked(f"not a regular admission file: {path}")
    return fd


def lease_from(fd):
    record = json.loads(os.pread(fd, 8192, 0))
    if not isinstance(record["owner"], str) or not isinstance(record["pid"], int) or any(
        not isinstance(pool, str) or any(type(demand[key]) is not int or demand[key] < 0
                                         for key in ("amount", "floor"))
        for pool, demand in record["claims"].items()
    ):
        raise Blocked("invalid active lease record")
    return record


def inherited(state, requested):
    fd = int(os.environ[LEASE_FD])
    record = lease_from(fd)
    path = state / f"lease-{uuid.UUID(record['id'])}.json"
    with os.fdopen(file_fd(path, os.O_RDONLY), "rb") as live:
        if not os.path.samestat(os.fstat(fd), os.fstat(live.fileno())) or flock_now(live.fileno()):
            raise Blocked(f"inherited lease is not active: {path}")
    for pool, demand in requested.items():
        held = record["claims"].get(pool)
        if held is None or held["amount"] < demand["amount"] or held["floor"] < demand["floor"]:
            raise Blocked(f"inherited lease {path} from {record['owner']} does not cover "
                          f"{list(demand['paths'])} ({pool}, request={demand['amount']}, "
                          f"floor={demand['floor']})")


def prepare_state(state):
    state.mkdir(mode=0o700, parents=True, exist_ok=True)
    status = state.lstat()
    if not stat.S_ISDIR(status.st_mode) or status.st_uid != os.getuid() or status.st_mode & 0o077:
        raise Blocked(f"admission directory must be owned by this user and private: {state}")


def reserve(state, requested, owner, free_space=available, dry_run=False, targets=(), *,
            policy=DEFAULT_POLICY, heavy=True):
    gate = state / "lock"
    with os.fdopen(file_fd(gate, os.O_RDWR | os.O_CREAT), "rb") as lock:
        deadline = time.monotonic() + 2
        while not flock_now(lock.fileno()):
            if time.monotonic() >= deadline:
                raise Blocked(f"admission transaction already in progress: {gate}")
            time.sleep(.05)
        active = []
        for path in state.glob("lease-*.json"):
            with os.fdopen(file_fd(path, os.O_RDONLY), "rb") as candidate:
                if flock_now(candidate.fileno()):
                    if not dry_run:
                        path.unlink()
                else:
                    active.append(lease_from(candidate.fileno()))
        budgets = []
        contention = None
        for pool, demand in requested.items():
            free = free_space(demand["paths"].values())
            competitors = [lease for lease in active if pool in lease["claims"]]
            reserved = sum(lease["claims"][pool]["amount"] for lease in competitors)
            floor = max([demand["floor"], *(lease["claims"][pool]["floor"] for lease in competitors)])
            amount = demand["amount"]
            needed = floor + reserved + amount
            budgets.append(f"{pool}: {gib(free)} free, {gib(needed)} needed")
            if free < needed:
                owners = ", ".join(f"{x['owner']} (pid {x['pid']}, {gib(x['claims'][pool]['amount'])})"
                                   for x in competitors) or "none"
                short = Short(f"{pool}: {gib(free)} free, {gib(needed)} needed "
                              f"(floor={gib(floor)}, build={gib(amount)}, reserved={gib(reserved)}). "
                              f"Active leases: {owners}.", free, needed, demand["paths"],
                              demand["floor"] + amount)
                if not short.waitable:
                    raise short
                contention = contention or short
        if contention:
            raise contention
        if heavy:
            limit = policy["max_heavy_jobs"]
            jobs = [lease for lease in active if lease.get("heavy", True)]
            if len(jobs) >= limit:
                owners = ", ".join(f"{lease['owner']} (pid {lease['pid']})" for lease in jobs)
                raise HostBusy(f"{len(jobs)} of {limit} heavy build jobs active: {owners}")
            max_load, min_memory = policy["max_load_1m"], policy["min_available_memory"]
            if max_load or min_memory:
                load, memory = host_resources()
                if max_load and load > max_load:
                    raise HostBusy(f"1-minute load average {load:.2f} exceeds {max_load}")
                if min_memory and memory < min_memory:
                    raise HostBusy(f"{gib(memory)} available memory, {gib(min_memory)} required")
                budgets.append(f"host: {len(jobs)} of {limit} heavy jobs, load {load:.2f}, "
                               f"{gib(memory)} available memory")
        if dry_run:
            return budgets
        lease_id = str(uuid.uuid4())
        path = state / f"lease-{lease_id}.json"
        fd = file_fd(path, os.O_RDWR | os.O_CREAT | os.O_EXCL)
        try:
            if not flock_now(fd):
                raise Blocked(f"cannot lock new lease {path}")
            claims = {pool: {key: demand[key] for key in ("amount", "floor")}
                      for pool, demand in requested.items()}
            data = json.dumps({"id": lease_id, "owner": owner, "pid": os.getpid(), "heavy": heavy,
                               "claims": claims, "targets": [str(Path(p).resolve()) for p in targets]}).encode()
            if os.write(fd, data) != len(data):
                raise Blocked(f"incomplete lease {path}")
            os.set_inheritable(fd, True)
            os.environ[LEASE_FD] = str(fd)
        except BaseException:
            os.close(fd)
            raise


def execute(argv):
    os.execvp(argv[0], argv)


def lease_wait_seconds():
    seconds = int(os.environ.get("JCODE_BUILD_WAIT_SECONDS", LEASE_WAIT_SECONDS))
    if not 0 <= seconds <= 3600:
        raise Blocked("JCODE_BUILD_WAIT_SECONDS must be 0–3600")
    return seconds


def admit(owner, dry_run, reserve_once, reclaim_once):
    timeout = lease_wait_seconds()
    deadline = None
    reclaimed = False
    while True:
        try:
            return reserve_once()
        except (Short, HostBusy) as error:
            host_busy = isinstance(error, HostBusy)
            if host_busy or error.waitable:
                if not dry_run and timeout and deadline is None:
                    deadline = time.monotonic() + timeout
                    resource = "host capacity" if host_busy else "disk reservations"
                    print(f"build admission: {owner} waiting up to {timeout}s for {resource}. {error}",
                          file=sys.stderr)
                if deadline is not None:
                    remaining = deadline - time.monotonic()
                    if remaining > 0:
                        time.sleep(min(.25, remaining))
                        continue
                    if host_busy:
                        raise HostBusy(f"host capacity wait timed out after {timeout}s: {error}") from error
                    error.wait_timeout = timeout
            if host_busy:
                raise
            if reclaimed:
                raise
            reclaimed = True
            reclaim_once(error)
            if dry_run:
                raise


def cargo_proxy(cargo):
    justrust = shutil.which("justrust")
    path = shutil.which(cargo)
    return path is not None and (Path(path).resolve().name == "justrust" or
                                (justrust is not None and os.path.samefile(path, justrust)))


def main(argv=None, free_space=available, now=time.time, roots=None):
    argv = sys.argv[1:] if argv is None else argv
    roots = temp_roots() if roots is None else roots
    if argv == ["--inventory"]:
        inventory(Path.home(), roots)
        return 0
    if argv[:1] == ["--reclaim"]:
        return reclaim_command(argv[1:], free_space, now, roots)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--owner", required=True)
    parser.add_argument("--kind", choices=("checkout", "dev", "release", "desktop"), default="dev")
    parser.add_argument("--units", type=int, default=1)
    parser.add_argument("--path", action="append", default=[])
    parser.add_argument("--aux-path", action="append", default=[])
    parser.add_argument("--workspace", action="append", default=[])
    parser.add_argument("--cargo", action="store_true", help="resolve storage from the Cargo command")
    parser.add_argument("--agent", action="store_true", help="use local agent budgets")
    parser.add_argument("--agent-arg", action="append", default=[], help="Cargo argument from a native caller")
    parser.add_argument("--check-inherited", action="store_true")
    parser.add_argument("--dry-run", action="store_true", help="show disk and host budgets, then stop")
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args(argv)
    command = args.command[1:] if args.command[:1] == ["--"] else args.command
    if not command and not (args.check_inherited or args.dry_run and not args.cargo):
        parser.error("a command is required")
    if args.check_inherited and args.dry_run:
        parser.error("--check-inherited and --dry-run cannot be combined")
    policy = DEFAULT_POLICY
    reclaimed = []
    kind = args.kind
    try:
        metadata = None
        context = None
        if args.cargo:
            cargo_args = command[1:]
            action_args = cargo_args[:cargo_args.index("--")] if "--" in cargo_args else cargo_args
            if cargo_action(cargo_args) not in BUILD_ACTIONS or any(
                word in ("-h", "--help", "-V", "--version") for word in action_args
            ):
                if args.dry_run:
                    print("build admission dry-run: this Cargo command does not build")
                    return 0
                execute(command)
            proxy_local = (os.environ.get("JUSTRUST_REMOTE") == "off" or
                           os.environ.get("JUSTRUST_CARGO_ROUTE") in ("0", "off", "false", "no"))
            if cargo_proxy(command[0]) and not proxy_local and not args.dry_run:
                # The proxy admits its local path after routing, before it seeds slots.
                execute(command)
            if args.kind == "dev" and any(word in ("-r", "--release", "--profile=release", "release",
                                                    "--profile=release-lto", "release-lto")
                                          for word in action_args):
                args.kind = "release"
            metadata = cargo_metadata(command[0], cargo_args)
            args.path.extend(cargo_storage(metadata))
        for manifest in args.workspace:
            args.path.extend(cargo_storage(cargo_metadata("cargo", ["--manifest-path", manifest])))
        home = Path.home()
        state = home / ".local/state/jcode/build-admission"
        prepare_state(state)
        if not args.path or not 1 <= args.units <= 8:
            raise Blocked("expected resolved build paths and 1–8 build units")
        if args.agent:
            cargo_args = cargo_args if args.cargo else args.agent_arg
            cargo = command[0] if args.cargo else os.environ.get("JUSTRUST_REAL_CARGO", "cargo")
            native_system = not args.cargo and native_system_cargo()
            if native_system:
                metadata = optional_metadata(cargo_args)
            kind, matched = agent_budget(cargo_args, args.path[0], args.path[-1], metadata)
            if (not args.check_inherited and LEASE_FD not in os.environ
                    and (args.cargo or native_system) and matched is not None):
                context = warm_context(cargo, cargo_args, metadata, state, command)
            reuse_parent = (not args.cargo and LEASE_FD in os.environ
                            and os.environ.get("JCODE_BUILD_ADMISSION_WARM") == "1")
            if kind.endswith("_warm") and not reuse_parent and (
                context is None or not has_warm_receipt(warm_receipt(state, context), matched)
            ):
                kind = kind.removesuffix("_warm") + "_cold"
        else:
            kind = args.kind
        auxiliary = args.aux_path[:]
        if args.kind != "checkout":
            auxiliary.extend((os.environ.get("TMPDIR") or "/tmp",
                              os.environ.get("CARGO_HOME") or home / ".cargo",
                              os.environ.get("RUSTUP_HOME") or home / ".rustup"))
            auxiliary.extend(os.environ[key] for key in ("SCCACHE_DIR", "XDG_CACHE_HOME")
                             if os.environ.get(key))
        def load_request():
            nonlocal policy
            policy = read_policy(state)
            return demands(args.path, auxiliary, policy, kind, args.units, state, args.dry_run, args.agent)

        requested = load_request()
        cache_path = dependency_cache_path(home)
        free = free_space([cache_path, *(path for pool in requested.values() for path in pool["paths"].values())])
        if free < WARN_FREE and not args.check_inherited:
            print(f"build admission warning: {gib(free)} free (below {gib(WARN_FREE)}). "
                  "Inspect with build-admission.py --inventory.", file=sys.stderr)
        if LEASE_FD in os.environ and not args.dry_run:
            inherited(state, requested)
        elif args.check_inherited:
            raise Blocked("no inherited build lease")
        else:
            def recover(short):
                nonlocal requested
                reclaimed.extend(reclaim(short, args.path, free_space, now, args.dry_run, roots))
                if not args.dry_run:
                    requested = load_request()

            budgets = admit(args.owner, args.dry_run, lambda: reserve(
                state, requested, args.owner, free_space, args.dry_run, args.path,
                policy=policy, heavy=args.kind != "checkout"), recover)
            for note in reclaimed:
                if note.startswith("removed "):
                    print(f"build admission: {note}", file=sys.stderr)
        if args.dry_run:
            print(f"build admission dry-run ({kind}): {'; '.join(budgets)}. No reclaim needed.")
        elif not args.check_inherited:
            os.environ.setdefault("JUSTRUST_DEPCACHE_MAX",
                                  str(dependency_cache_cap(free_space([cache_path]))))
            if args.agent:
                os.environ["JCODE_BUILD_ADMISSION_WARM"] = "1" if kind.endswith("_warm") else "0"
            if context is not None:
                expire_warm_receipts(state, now())
                return supervise_build(command, lambda: refresh_warm_receipt(
                    context, cargo, cargo_args, metadata, state, command, args.path, args.cargo
                ))
            execute(command)
    except Short as error:
        build_usage = usage(sorted({Path(path).resolve() for path in args.path}
                                   & set(map(Path, error.paths))))
        label = "dry-run (would block)" if args.dry_run else "blocked"
        action = "Retry when the active build finishes." if error.waitable else "Free space on this filesystem, then retry."
        if error.wait_timeout:
            action = f"Disk reservation wait timed out after {error.wait_timeout}s. {action}"
        print(f"build admission {label}: {args.owner}: {error} Budget: {kind}. Build output: {build_usage}. "
              f"Reclaim: {'; '.join(reclaimed) or 'not needed for lease contention'}. {action}",
              file=sys.stderr)
        return 75
    except (Blocked, OSError, ValueError, KeyError, IndexError, StopIteration, AttributeError, TypeError,
            RuntimeError, subprocess.SubprocessError, plistlib.InvalidFileException) as error:
        print(f"build admission blocked: owner={args.owner} cwd={Path.cwd()} "
              f"paths={args.path + args.workspace} policy={kind} "
              f"floor={policy['agent_floor' if args.agent else 'floor']} B request={policy[kind] * args.units} B: {error}",
              file=sys.stderr)
        return 75
    return 0


if __name__ == "__main__":
    sys.exit(main())
