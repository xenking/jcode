"""Freeze a workspace-scoped local Jcode corpus. Never execute transcript contents."""

import argparse
from collections import Counter, defaultdict
from contextlib import closing
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import random
import re
import secrets
import shutil
import sqlite3
import stat
import subprocess
import tempfile
import tomllib

SNAP = re.compile(r"session_[A-Za-z0-9_-]+")
HANDLE = re.compile(rb"result:([0-9a-f]{64})")
PROFILES = {"scout", "sonic", "task", "reviewer", "research", "default", "main"}
LEDGER = "request-usage-v1.sqlite3"


def dump(path, value):
    with path.open("x", encoding="utf8") as f:
        json.dump(value, f, sort_keys=True, ensure_ascii=False, indent=2)
        f.write("\n")


def stamp(value):
    if not isinstance(value, str):
        return None
    try:
        parsed = datetime.fromisoformat(value)
        if parsed.tzinfo:
            return parsed.timestamp()
    except ValueError:
        pass
    return None


def family(name):
    name = str(name or "").lower()
    for part, label in [("gpt", "openai"), ("claude", "claude"), ("deepseek", "deepseek"),
                        ("gemini", "gemini"), ("qwen", "qwen"), ("kimi", "kimi")]:
        if part in name:
            return label
    return "unknown"


def sha(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def identity(path):
    try:
        s = path.lstat()
    except FileNotFoundError:
        return None
    if not stat.S_ISREG(s.st_mode):
        raise ValueError("non_regular_file")
    return s.st_dev, s.st_ino, s.st_size, s.st_mtime_ns, s.st_ctime_ns


def group(home, sid):
    root = home / "session-tool-results" / sid
    if root.is_symlink() or root.parent.is_symlink():
        raise ValueError("artifact_symlink")
    files = [home / "sessions" / (sid + suffix) for suffix in (".json", ".journal.jsonl", ".tool-surface")]
    if root.is_dir():
        files.extend(sorted(p for p in root.iterdir() if re.fullmatch("[a-f0-9]{64}", p.name)))
    return {p: identity(p) for p in files}


def stable_copy(home, target, sid, end, version=None):
    for _ in range(3):
        before = group(home, sid)
        if version and tuple(before[home / 'sessions' / (sid + x)] for x in ('.json', '.journal.jsonl')) != version:
            raise ValueError('metadata_changed')
        if any(k and k[3] / 1e9 >= end for k in before.values()):
            raise ValueError("changed_after_cutoff")
        with tempfile.TemporaryDirectory(dir=target.parent) as d:
            stage = Path(d)
            info = []
            handles = set()
            artifacts = set()
            try:
                for source, fingerprint in before.items():
                    if fingerprint is None:
                        continue
                    rel = source.relative_to(home)
                    dest = stage / rel
                    dest.parent.mkdir(parents=True, exist_ok=True)
                    with os.fdopen(os.open(source, os.O_RDONLY | os.O_NOFOLLOW), "rb") as f, dest.open("xb") as out:
                        shutil.copyfileobj(f, out, 1024 * 1024)
                    os.utime(dest, ns=(fingerprint[3], fingerprint[3]))
                    digest = sha(dest)
                    row = dict(path=str(rel), size=dest.stat().st_size, mtime_ns=fingerprint[3], sha256=digest)
                    if source.parent.name == "sessions":
                        data = dest.read_bytes()
                        handles.update(h.decode() for h in HANDLE.findall(data))
                        if source.name.endswith(".jsonl"):
                            row.update(records=data.count(b"\n"), complete_end=data.rfind(b"\n") + 1)
                    elif digest == source.name:
                        artifacts.add(digest)
                    if row["size"] != fingerprint[2] or sha(source) != digest:
                        break
                    info.append(row)
                else:
                    if group(home, sid) != before:
                        continue
                    for row in info:
                        dest = target / row["path"]
                        dest.parent.mkdir(parents=True, exist_ok=True)
                        (stage / row["path"]).rename(dest)
                    return info, len(handles - artifacts), len(artifacts)
            except FileNotFoundError:
                pass
    raise ValueError("unstable_files")


def worktrees(workspace, inventory):
    if inventory:
        data = inventory.read_text().splitlines()
    else:
        data = subprocess.check_output(
            ["git", "-C", workspace, "worktree", "list", "--porcelain"], text=True
        ).splitlines()
    common = subprocess.check_output(
        ["git", "-C", workspace, "rev-parse", "--path-format=absolute", "--git-common-dir"], text=True
    ).strip()
    roots = {workspace: "original"}
    for line in data:
        if not line.startswith("worktree "):
            continue
        p = Path(line[9:]).resolve()
        if p in roots or not p.is_dir():
            continue
        result = subprocess.run(
            ["git", "-C", p, "rev-parse", "--path-format=absolute", "--git-common-dir"],
            capture_output=True, text=True,
        )
        if result.returncode == 0 and Path(result.stdout.strip()).resolve() == Path(common).resolve():
            roots[p] = "checkout_%02d" % len(roots)
    return roots


def read_meta(snapshot, journal, roots, linked, commits):
    doc = {}
    messages = []
    partial = []
    if snapshot.is_file():
        identity(snapshot)
        data = snapshot.read_bytes()
        if not linked and not any(os.fsencode(p) in data for p in roots) and not re.search(rb'"parent_id"\s*:\s*"session_', data[:3000]):
            return None
        try:
            doc = json.loads(data)
        except (UnicodeError, json.JSONDecodeError):
            raise ValueError("invalid_snapshot") from None
        messages = doc.pop("messages", [])
    else:
        partial.append("journal_only")
    if journal.is_file():
        identity(journal)
        with journal.open("rb") as f:
            for line in f:
                try:
                    row = json.loads(line)
                except (UnicodeError, json.JSONDecodeError):
                    partial.append("invalid_journal")
                    continue
                updates = row.get("meta", {})
                if updates.get("compaction_unchanged"):
                    updates.pop("compaction", None)
                doc.update(updates)
                messages.extend(row.get("append_messages", []))
    directory = doc.get("working_dir")
    if not directory or not Path(directory).is_absolute():
        return None
    directory = Path(os.path.realpath(directory))
    worker = bool(doc.get("is_swarm_worker") or linked)
    if directory not in roots:
        if not (worker and (doc.get("parent_id") or linked)):
            return None
        # Removed worktrees need independent proof beyond a plausible directory name.
        if not any(isinstance(git := entry.get("working_git"), dict)
                   and git.get("root") == str(directory)
                   and git.get("head") in commits
                   for entry in doc.get("env_snapshots", [])):
            return None
    # A selfdev client sets is_canary. Headless workers always set is_debug.
    if doc.get("is_test") or (doc.get("is_debug") and not worker):
        raise ValueError("test_or_debug")
    if doc.get("agent_started") and not doc.get("is_swarm_worker") and not linked:
        raise ValueError("service")
    if doc.get("side_question_message_start") is not None:
        raise ValueError("side_question")
    user = [m for m in messages if m.get("role") == "user" and m.get("display_role") in (None, "user")
            and any(c.get("type") == "text" for c in m.get("content", []))]
    first = " ".join(str(c.get("text", "")) for m in user[:1] for c in m.get("content", []))[:4096]
    if re.search(r"\[e2e:|VERIFY_PROBE_SKILL_BODY|^\s*(?:bench(?:mark)?|smoke[-_ ]?test|fixture)\b|Astra_Ultra_Jcode_P0_P1", first, re.I):
        raise ValueError("fixture")
    if not user and not (linked or doc.get("is_swarm_worker")):
        raise ValueError("no_user")
    if not worker and not doc.get("parent_id") and (
        re.search(r"(?i)^(?:/)?(?:ping|hello|hi|test|ok|hey|echo|smoke|probe)\b", first.strip())
        or re.search(r"(?i)\b(?:reply|say|return|output|respond|print|answer|echo)\b.{0,55}\b(?:only|exactly|verbatim|nothing else|single word|one word)\b", first)
        or re.search(r"(?i)\b(?:smoke.test|test probe|harness test|fixture|synthetic|e2e:|lorem ipsum|benchmark run)\b", first)
        or re.fullmatch(r"(?is)\s*(?:say|reply|respond|print|echo)\s+.{0,70}", first)
    ):
        raise ValueError("control_prompt")
    if not worker and not doc.get("parent_id"):
        natural_goal = re.search(
            r"(?i)[^\x00-\x7f]{3,}|\?|\b(fix|help|refactor|implement|improve|crash|bug|install|design|optimize|investigate|add|issue|repo|repository|commits?|code)\b",
            first,
        )
        if not natural_goal or len(first.strip()) < 12:
            raise ValueError("unconfirmed_user_task")
    counts = Counter(m.get("role") for m in messages)
    if not counts["assistant"]:
        raise ValueError("no_request_boundary")
    if messages[-1].get("role") != "assistant" or any(
        b.get("type") == "tool_use" for b in messages[-1].get("content", [])
    ):
        partial.append("unfinished")
    if doc.get("compaction"):
        partial.append("checkpoint")
    tools = Counter(b.get("name") for m in messages for b in m.get("content", []) if b.get("type") == "tool_use")
    profile = doc.get("agent_profile") or "default"
    return dict(dir=directory, id=doc.get("id"), parent=doc.get("parent_id"),
                created=stamp(doc.get("created_at")), updated=stamp(doc.get("updated_at")),
                is_worker=bool(doc.get("is_swarm_worker") or linked), family=family(doc.get("model")),
                profile=profile if profile in PROFILES else "custom", turns=len(user),
                requests_approx=counts["assistant"], partial=sorted(set(partial)),
                edited=bool(tools.keys() & {"edit", "write", "apply_patch", "multiedit"}),
                calls=sum(tools.values()), compressed=bool(doc.get("compaction")))


def snapshot_ledger(home, db):
    src = home / LEDGER
    if not src.is_file():
        return set()
    identity(src)
    with closing(sqlite3.connect(src.as_uri() + "?mode=ro", uri=True)) as live:
        live.execute("PRAGMA query_only=ON")
        live.execute("BEGIN")
        schema = {t for t, in live.execute("SELECT name FROM sqlite_master WHERE type='table'")}
        live.backup(db)
        live.rollback()
    return schema


def restrict(db, tables, ids, start, end, dest):
    if "requests" not in tables:
        return {}
    if tables - {"requests", "request_stats", "unknown_attempts", "request_context", "session_first_prefix", "worker_runs"}:
        raise ValueError("Unknown ledger schema. Review new tables before exporting.")
    db.create_function("utc", 1, stamp)
    db.execute("CREATE TEMP TABLE selected (sid TEXT PRIMARY KEY)")
    db.executemany("INSERT INTO selected VALUES (?)", ((i,) for i in ids))
    for table, key in (("requests", "at"), ("unknown_attempts", "at"), ("request_context", "at"), ("worker_runs", "spawned_at")):
        if table in tables:
            db.execute(f"DELETE FROM {table} WHERE session_id NOT IN selected OR utc({key}) IS NULL OR utc({key})<? OR utc({key})>=?", (start, end))
    if "worker_runs" in tables:
        db.execute("DELETE FROM worker_runs WHERE coordinator_session_id NOT IN selected OR utc(ended_at)>=?", (end,))
    if "request_stats" in tables:
        db.execute("DELETE FROM request_stats WHERE request_id NOT IN (SELECT request_id FROM requests)")
    if "session_first_prefix" in tables:
        db.execute("""DELETE FROM session_first_prefix WHERE session_id NOT IN selected OR NOT EXISTS
                    (SELECT 1 FROM request_context c WHERE c.request_id=session_first_prefix.request_id
                     AND c.session_id=session_first_prefix.session_id)""")
    db.commit()
    if db.execute("PRAGMA foreign_key_check").fetchone() or db.execute("PRAGMA integrity_check").fetchone() != ("ok",):
        raise ValueError("ledger_integrity")
    counts = {t: db.execute(f"SELECT COUNT(*) FROM {t}").fetchone()[0] for t in tables}
    db.execute("VACUUM INTO ?", (str(dest / LEDGER),))
    return counts


def links(home, db, tables, end):
    parents = {}
    if "worker_runs" in tables:
        for child, parent, at in db.execute("SELECT session_id,coordinator_session_id,spawned_at FROM worker_runs"):
            if (stamp(at) or end) < end:
                parents[child] = parent
    registries = []
    for file in (home / "state/swarm").glob("*.json"):
        try:
            info = identity(file)
            if not info or info[3] >= end * 1e9:
                continue
            record = json.loads(file.read_bytes())
            if identity(file) != info:
                continue
        except (ValueError, OSError):
            continue
        owner = record.get("coordinator_session_id")
        members = []
        for member in record.get("members", []):
            sid = member.get("session_id")
            if owner and sid and member.get("role", "").lower() in {"agent", "worker"} and sid != owner:
                parents.setdefault(sid, owner)
                members.append({k: member.get(k) for k in ("session_id", "role", "status", "terminal_since_unix_ms")})
        registries.append(dict(coordinator_session_id=owner, members=members, updated_at_unix_ms=record.get("updated_at_unix_ms")))
    return parents, registries


def freeze(home, workspace, directory, end, inventory, days, seed):
    if (home / "sessions").is_symlink() or not (home / "sessions").is_dir():
        raise ValueError("sessions_directory")
    roots = worktrees(workspace, inventory)
    corpus = directory / "snapshot"
    (corpus / "sessions").mkdir(parents=True)
    rejected = Counter()
    meta = {}
    commits = set(subprocess.check_output(
        ["git", "-C", workspace, "rev-list", "--all"], text=True).splitlines())
    commits.update(h[:10] for h in list(commits))
    with closing(sqlite3.connect(":memory:")) as db:
        db.execute("PRAGMA temp_store=MEMORY")
        tables = snapshot_ledger(home, db)
        parents, registries = links(home, db, tables, end)
        folder = home / "sessions"
        ids = {f.name.split(".")[0] for pat in ("session_*.json", "session_*.journal.jsonl")
               for f in folder.glob(pat) if SNAP.fullmatch(f.name.split(".")[0])}
        for sid in sorted(ids):
            snap, journal = [folder / (sid + ext) for ext in (".json", ".journal.jsonl")]
            try:
                if max((identity(p) or (0, 0, 0, 0))[3] for p in (snap, journal)) < (end - max(days, 90) * 86400) * 1e9:
                    continue
                version = (identity(snap), identity(journal))
                row = read_meta(snap, journal, roots, sid in parents, commits)
                if row is None:
                    continue
                if "journal_only" in row["partial"]:
                    raise ValueError("journal_only")
                if row["id"] != sid:
                    raise ValueError("id_mismatch")
                if not row["updated"] or not row["created"] or row["updated"] >= end or row["created"] >= end:
                    raise ValueError("outside_end")
                if sid in parents and row["parent"] and parents[sid] != row["parent"]:
                    raise ValueError("conflicting_parent")
                row["parent"] = parents.get(sid, row["parent"])
                row["version"] = version
                meta[sid] = row
            except (ValueError, KeyError, TypeError, AttributeError, OSError) as exc:
                reason = str(exc) if re.fullmatch("[a-z_]+", str(exc)) else "unreadable"
                rejected[reason] += 1
        def selected(days):
            return {s for s, r in meta.items() if not r["is_worker"] and not r["parent"]
                    and r["dir"] in roots and r["created"] >= end - days * 86400}
        if days == 30 and len(selected(days)) < 20:
            days = 90
        root_ids = selected(days)
        trees = {s: s for s in root_ids}
        while True:
            more = {s: trees[r["parent"]] for s, r in meta.items() if s not in trees
                    and r["parent"] in trees and r["created"] >= end - days * 86400
                    and (r["dir"] in roots or r["is_worker"])}
            if not more:
                break
            trees.update(more)
        rejected["out_of_window_or_unconfirmed_lineage"] += sum(
            r["dir"] in roots and s not in trees for s, r in meta.items())
        permutation = sorted(root_ids)
        random.Random(seed).shuffle(permutation)
        holdout = set(permutation[:round(len(permutation) / 5)])
        aliases = {s: secrets.token_hex(10) for s in trees}
        for sid in sorted(trees):
            directory_path = meta[sid]["dir"]
            if directory_path not in roots:
                roots[directory_path] = "archived_%03d" % len(roots)
        sessions = []
        for sid in sorted(trees, key=lambda s: (s != trees[s], meta[s]["created"], s)):
            row = meta[sid]
            try:
                if trees[sid] not in aliases:
                    raise ValueError("missing_root")
                if row["version"] != tuple(identity(folder / (sid + x)) for x in (".json", ".journal.jsonl")):
                    raise ValueError("metadata_changed")
                files, missing, artifacts = stable_copy(home, corpus, sid, end, row['version'])
            except (ValueError, OSError) as exc:
                aliases.pop(sid, None)
                rejected[str(exc) if isinstance(exc, ValueError) else "copy_failed"] += 1
                continue
            row.pop("version")
            row["group"] = roots[row.pop("dir")]
            if missing:
                row["partial"].append("missing_handles")
            row.update(alias=aliases[sid], tree=aliases[trees[sid]], files=files, missing=missing, artifacts=artifacts,
                       split="holdout" if trees[sid] in holdout else "dev", role="worker" if row.pop("is_worker") else "main")
            sessions.append(row)
        if not sessions:
            raise ValueError("no_verified_sessions")
        for i, reg in enumerate(registries):
            if reg["coordinator_session_id"] not in aliases:
                continue
            reg["members"] = [m for m in reg["members"] if m["session_id"] in aliases]
            (corpus / "state/swarm").mkdir(parents=True, exist_ok=True)
            dump(corpus / f"state/swarm/{i}.json", reg)
        ledger = restrict(db, tables, aliases, end - days * 86400, end, corpus)
    cfg = home / "config.toml"
    config_hash = None
    saved_settings = directory / "compaction.json"
    if cfg.is_file():
        raw = cfg.read_bytes()
        settings = tomllib.loads(raw.decode("utf-8"))
        config_hash = hashlib.sha256(raw).hexdigest()
        dump(directory / "compaction.json", settings.get("compaction", {}))
        saved_settings.chmod(0o400)
    for p in corpus.rglob("*"):
        if p.is_file():
            p.chmod(0o400)
    report = dict(version=3, end=datetime.fromtimestamp(end, timezone.utc).isoformat(), days=days,
                  seed=seed, groups={v: str(k) for k, v in roots.items()}, ledger=ledger,
                  config_hash=config_hash, sessions=sessions,
                  compaction_sha256=sha(saved_settings) if saved_settings.is_file() else None,
                  extra={str(p.relative_to(corpus)): sha(p) for p in corpus.rglob("*")
                         if p.is_file() and (p.name == LEDGER or "state" in p.relative_to(corpus).parts)})
    dump(directory / "manifest.json", report)
    dump(directory / "exclusions.json", rejected)
    print(json.dumps(dict(days=days, sessions=len(sessions), trees=len(set(r["tree"] for r in sessions)),
                          roles=Counter(r["role"] for r in sessions), splits=Counter(r["split"] for r in sessions),
                          ledger=ledger, exclusions=rejected)))


def main():
    os.umask(0o077)
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--home", type=Path, required=True)
    p.add_argument("--workspace", type=Path, required=True)
    p.add_argument("--inventory", type=Path)
    p.add_argument("--out", type=Path, required=True)
    p.add_argument("--end", required=True)
    p.add_argument("--days", type=int, default=30)
    p.add_argument("--seed", type=int, default=30122026)
    a = p.parse_args()
    if not stamp(a.end) or a.days < 1:
        p.error("use a timezone-aware end and a positive number of days")
    target = a.out.resolve()
    if target.is_relative_to(a.workspace.resolve()) or any((d / ".git").exists() for d in [target, *target.parents]):
        p.error("save private data outside Git")
    target.mkdir(mode=0o700, parents=True, exist_ok=False)
    freeze(a.home.resolve(), a.workspace.resolve(), target, stamp(a.end), a.inventory, a.days, a.seed)


if __name__ == "__main__":
    main()
