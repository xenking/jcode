#!/usr/bin/env python3
"""Offline comparison of saved views against weak references in the same session."""

import argparse
from bisect import bisect_right
from collections import Counter, defaultdict
from contextlib import ExitStack
from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import stat
import sys
import tempfile

from matrix import (
    ARMS, SEAL_NAME, VERSION, campaign_lock, complete_run, identity, load_plan,
    parity_inputs, run_path, verify_builds, verify_inputs,
)

TOOLS = ("agentgrep", "bash", "batch", "bg", "codemode", "exec", "read", "read_result")
COMMANDS = {"bash", "bg"}
EDITS = {"edit", "write", "apply_patch", "multi_edit"}
KS = (1, 3, 5, 10, 20)
HEX = re.compile(r"[a-f0-9]{64}")
LABEL = re.compile(r"[a-f0-9]{20}")
HANDLE = re.compile(r"result:([a-f0-9]{64})")
ANSI = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")
FILE = r"(?:[A-Za-z0-9_.+@~/-]+)"
PATH_LINE = re.compile(rf"^({FILE}):([1-9]\d*)(?::\d+)?:\s*(.*)$")
LOCATION = re.compile(rf"^\s*-->\s+({FILE}):([1-9]\d*):[1-9]\d*\s*$")
NUMBERED = re.compile(r"^\s*([1-9]\d*)\t(.*)$")
GREP = re.compile(r"^      - @ ([1-9]\d*) (.*)$")
ERROR = re.compile(r"^(?:error(?:\[E\d{4}\])?|fatal error|Exception)(?::\s*.+)$", re.I)
SYMBOL = re.compile(
    r"\b(?:fn|def|function|class|trait|struct|enum|interface|type|const)\s+([A-Za-z_]\w*)\b"
)
TEXT_FIELDS = {
    "read": (), "edit": ("old_string", "new_string"), "write": ("content",),
    "multi_edit": (), "bash": ("command",),
    "bg": ("command",), "agentgrep": ("query",), "grep": ("pattern",),
    "search": ("query",), "codemode": ("code",), "exec": ("code",),
}
MAX_ORIGINAL = 64 * 1024 * 1024
DEFAULT_READ_LIMIT = 5000


class Invalid(ValueError):
    pass


def check(ok, reason):
    if not ok:
        raise Invalid(reason)


def sha(value):
    if isinstance(value, str):
        value = value.encode("utf-8")
    return hashlib.sha256(value).hexdigest()


def match(pattern, value):
    return isinstance(value, str) and pattern.fullmatch(value)


def integer(value, minimum=0):
    return type(value) is int and value >= minimum


def private_bytes(path, root=None):
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
    if root is None:
        fd = os.open(path, flags)
    else:
        check(path.is_relative_to(root) and path.resolve() == path, "unsafe_input_path")
        parts = path.relative_to(root).parts
        check(parts and ".." not in parts, "unsafe_input_path")
        directory = os.open(root, flags | os.O_DIRECTORY)
        try:
            for part in parts[:-1]:
                child = os.open(part, flags | os.O_DIRECTORY, dir_fd=directory)
                os.close(directory)
                directory = child
            fd = os.open(parts[-1], flags, dir_fd=directory)
        finally:
            os.close(directory)
    with os.fdopen(fd, "rb") as stream:
        mode = os.fstat(stream.fileno()).st_mode
        check(stat.S_ISREG(mode), "unsafe_input_file")
        check(not mode & 0o077, "nonprivate_input_file")
        return stream.read()


def private_root(path):
    path = path.parent.resolve() / path.name
    check(path.resolve() == path, "unsafe_input_path")
    check(stat.S_ISDIR(path.lstat().st_mode) and not path.stat().st_mode & 0o077,
          "nonprivate_input_directory")
    return path


def source_bytes(root, file):
    rel = Path(file["path"])
    check(not rel.is_absolute() and ".." not in rel.parts, "unsafe_snapshot_path")
    raw = private_bytes(root / rel, root)
    check(len(raw) == file["size"] and sha(raw) == file["sha256"], "snapshot_file_mismatch")
    return raw


def lines(text):
    """Equivalent to Rust str::lines, including CRLF handling."""
    parts = text.split("\n")
    return [p.removesuffix("\r") for p in parts[:-1]] + ([parts[-1]] if parts[-1] else [])


def transformed(value):
    return (value.startswith(("Result stored (", "[elided tool_result ", "Context digest ("))
            or "[Original: use read_result result:" in value
            or "[Tool output truncated by jcode:" in value)


def original(value, root, session, files):
    check(isinstance(value, str), "nontext_original")
    size = None
    if value.startswith("Result stored ("):
        receipt = re.fullmatch(r"Result stored \((\d+) bytes\)(.*)", value, flags=re.S)
        check(receipt, "unrecognized_receipt")
        size, suffix = int(receipt[1]), receipt[2]
        if suffix.startswith(". Use read_result.\n"):
            descriptor = json.loads(suffix.split("\n", 1)[1])
            check(isinstance(descriptor, dict) and type(descriptor.get("bytes")) is int
                  and descriptor["bytes"] == size, "receipt_length_mismatch")
            handle = descriptor.get("handle")
        else:
            check(suffix.startswith(": "), "unrecognized_receipt")
            handle = re.split(r"[.\n]", suffix[2:], maxsplit=1)[0]
    elif value.startswith("[elided tool_result "):
        handle = value.removesuffix("]").rpartition("; use read_result ")[2] if value.endswith("]") else None
    elif "\n[Original: use read_result " in value:
        handle = value.removesuffix("]").rpartition("\n[Original: use read_result ")[2] if value.endswith("]") else None
    else:
        check(not transformed(value), "transformed_original")
        return value
    found = match(HANDLE, handle)
    check(found, "invalid_result_handle")
    digest = found[1]
    file = files.get(f"session-tool-results/{session}/{digest}")
    check(file is not None, "unstaged_artifact")
    check(file["sha256"] == digest and integer(file["size"]) and file["size"] <= MAX_ORIGINAL
          and (size is None or file["size"] == size), "artifact_metadata_mismatch")
    value = source_bytes(root, file).decode("utf-8")
    check(not transformed(value), "transformed_artifact")
    return value


@dataclass
class Call:
    at: int
    name: str
    args: dict


@dataclass
class History:
    calls: list
    call_ids: dict
    results: dict
    text: list
    incomplete: bool


def events(root, sample, files):
    """Use the snapshot then journal append order used by cases.events."""
    groups = []
    incomplete = False
    for suffix in (".json", ".journal.jsonl"):
        file = files.get(f'sessions/{sample["id"]}{suffix}')
        if file is None:
            continue
        raw = source_bytes(root, file)
        if suffix == ".json":
            groups.append(json.loads(raw).get("messages", []))
        else:
            for record in raw.splitlines(keepends=True):
                try:
                    check(record.endswith(b"\n"), "partial_journal")
                    entry = json.loads(record)
                    groups.append(entry.get("append_messages", []))
                except (ValueError, AttributeError):
                    incomplete = True
                    break
    check(groups, "missing_session_events")
    seen = set()
    for group in groups:
        for event in group:
            key = event.get("id")
            check(isinstance(key, str) and key, "invalid_event_id")
            if key not in seen:
                seen.add(key)
                yield event, incomplete


def history(root, sample, files):
    calls, ids, results, texts = [], {}, {}, []
    incomplete = any(value != "missing_handles" for value in sample.get("partial", []))
    at = 0
    for event, partial in events(root, sample, files):
        incomplete |= partial
        role = event.get("role")
        for block in event.get("content", []):
            at += 1
            if role == "assistant" and block.get("type") == "tool_use":
                key, name, args = block.get("id"), block.get("name"), block.get("input")
                if not isinstance(key, str) or not key or not isinstance(name, str):
                    incomplete = True
                    continue
                key = sha(key)
                if key in ids:
                    ids[key] = None
                else:
                    call = Call(at, name, args if isinstance(args, dict) else {})
                    ids[key] = call
                    calls.append((key, call))
            elif block.get("type") == "tool_result":
                key = block.get("tool_use_id")
                if isinstance(key, str):
                    key = sha(key)
                    result = (at, block.get("content"), block.get("is_error") is True)
                    results[key] = result if key not in results else None
            elif role in ("assistant", "user") and block.get("type") == "text":
                if isinstance(block.get("text"), str):
                    texts.append((at, block["text"]))
    return History([call for key, call in calls if ids[key] is not None], ids, results, texts, incomplete)


@dataclass
class Line:
    text: str
    path: str | None = None
    number: int | None = None
    header: int | None = None
    diagnostic: str | None = None


def path_value(value):
    if not isinstance(value, str) or not re.fullmatch(FILE, value):
        return None
    path = PurePosixPath(value)
    return str(path) if ".." not in path.parts and str(path) not in (".", "/") else None


def same_path(a, b):
    if a is None or b is None:
        return False
    if a == b:
        return True
    # Match an explicit repo-relative multi-segment path against an absolute call path.
    absolute, relative = (a, b) if a.startswith("/") else (b, a)
    return absolute.startswith("/") and not relative.startswith("/") and "/" in relative and absolute.endswith("/" + relative)


def source_lines(raw, call):
    result = []
    header = path = diagnostic = None
    grep_mode = call.name == "agentgrep" and call.args.get("mode", "grep") == "grep"
    paths_only = call.name == "agentgrep" and call.args.get("paths_only") is True
    read_path = path_value(call.args.get("file_path")) if call.name == "read" else None
    for index, raw_line in enumerate(lines(raw), 1):
        text = ANSI.sub("", raw_line)
        item = Line(text)
        if not text.strip():
            pass
        elif read_path and (found := NUMBERED.fullmatch(text)):
            item = Line(found[2], read_path, int(found[1]))
        elif paths_only:
            item.path = path_value(text)
        elif grep_mode and (found := GREP.fullmatch(text)) and path:
            item = Line(found[2], path, int(found[1]), header)
        elif grep_mode and index > 2 and not text.startswith((" ", "... ")):
            path, header = path_value(text), index
            item.path = path
        elif call.name == "agentgrep" and call.args.get("mode") == "find" and index > 2:
            item.path = path_value(re.sub(r"^\d+\. ", "", text))
        elif (found := LOCATION.fullmatch(text)):
            item.path, item.number = path_value(found[1]), int(found[2])
            item.header = diagnostic
            if diagnostic:
                result[diagnostic - 1].path = item.path
                result[diagnostic - 1].number = item.number
                diagnostic = None
        elif (found := PATH_LINE.fullmatch(text)):
            item = Line(found[3], path_value(found[1]), int(found[2]))
        if ERROR.fullmatch(text.strip()):
            diagnostic = index
            item.diagnostic = text.strip()
        if diagnostic and index > diagnostic + 3:
            diagnostic = None
        result.append(item)
    return result


def requested_range(args):
    start, end, offset, limit = (args.get(key) for key in ("start_line", "end_line", "offset", "limit"))
    if (start is not None and not integer(start, 1) or end is not None and not integer(end, 1)
            or offset is not None and not integer(offset) or limit is not None and not integer(limit, 1)):
        return None
    if (start is not None or end is not None) and offset is not None and (start or 1) != offset + 1:
        return None
    lo = start or (offset or 0) + 1
    hi = end if end is not None else lo + (limit or DEFAULT_READ_LIMIT) - 1
    return (lo, hi) if lo <= hi else None


def patch_values(patch):
    """Keep edit evidence scoped to a file, including moves and unified diffs."""
    if not isinstance(patch, str):
        return []
    lines = patch.splitlines()
    native = any(line.strip() == "*** Begin Patch" for line in lines)
    entries, paths, body = [], [], []

    def flush():
        for path in dict.fromkeys(paths):
            if path and path != "/dev/null":
                entries.append(("apply_patch", path, None, None, tuple(body)))

    def unified_path(header, prefix):
        name = header[4:].split("\t", 1)[0].strip()
        return path_value(name.removeprefix(prefix))

    i = old = new = 0
    while i < len(lines):
        line = lines[i]
        i += 1
        if not native and (old or new):
            if line.startswith("\\ "):
                continue
            if line.startswith((" ", "+", "-")):
                old -= int(line[0] != "+")
                new -= int(line[0] != "-")
                if old < 0 or new < 0:
                    return []
                body.append(line[1:])
                continue
            return []
        if not native and (hunk := re.match(r"@@ -\d+(?:,(\d+))? \+\d+(?:,(\d+))? @@", line)):
            old, new = (int(n or "1") for n in hunk.groups())
            continue
        if native and (match := re.fullmatch(r"\*\*\* (?:Add|Delete|Update) File: (.+)", line)):
            flush()
            paths, body = [path_value(match[1].strip())], []
        elif native and line.startswith("*** Move to: "):
            paths.append(path_value(line.removeprefix("*** Move to: ").strip()))
        elif not native and line.startswith("--- ") and i < len(lines) and lines[i].startswith("+++ "):
            flush()
            paths = [unified_path(line, "a/"), unified_path(lines[i], "b/")]
            body = []
            i += 1
        elif line.startswith(("+", "-", " ")) and paths:
            body.append(line[1:])
    if old or new:
        return []
    flush()
    return entries


def values(call):
    args = call.args
    if call.name == "apply_patch":
        return patch_values(args.get("patch_text"))
    fields = TEXT_FIELDS.get(call.name, ())
    texts = [args.get(key) for key in fields]
    if call.name in EDITS and isinstance(args.get("edits"), list):
        for edit in args["edits"]:
            if isinstance(edit, dict):
                texts.extend((edit.get("old_string"), edit.get("new_string")))
    if call.name == "batch" and isinstance(args.get("tool_calls"), list):
        calls = []
        for item in args["tool_calls"]:
            if isinstance(item, dict) and isinstance(item.get("tool"), str):
                nested = next((item[field] for field in ("parameters", "arguments", "args", "input")
                               if field in item), None)
                if isinstance(nested, dict) and item["tool"] != "batch":
                    calls.extend(values(Call(call.at, item["tool"], nested)))
        return calls
    path = path_value(args.get("file_path"))
    read = requested_range(args) if call.name == "read" else None
    handle = args.get("handle") if call.name == "read_result" else None
    return [(call.name, path, read, handle, tuple(t for t in texts if isinstance(t, str) and t))]


def token_in(token, text):
    return bool(re.search(r"(?<![\w./-])" + re.escape(token) + r"(?![\w./-])", text))


def references(source, future, texts, prior, original_sha, initial):
    """Turn explicit value fields and prose into weak reference candidates."""
    entries = [entry for call in future for entry in values(call)]
    matches = Counter()
    earlier_reads = [entry for call in prior for entry in values(call) if entry[2]]
    edits = []
    for name, path, bounds, handle, strings in entries:
        if name == "read_result":
            matches["read_result"] += 1
            matches["read_result_same_original"] += handle == "result:" + original_sha
        if name in COMMANDS and initial.name in COMMANDS:
            command = initial.args.get("command")
            matches["repeated_exact_command"] += isinstance(command, str) and bool(command) and strings == (command,)
        if name in EDITS and path:
            edits.append(path)
        if bounds:
            if any(same_path(path, edit) for edit in edits):
                matches["after_edit_read"] += 1
                if any(same_path(path, prev_path) and max(bounds[0], prev[0]) <= min(bounds[1], prev[1])
                       for _, prev_path, prev, _, _ in earlier_reads):
                    matches["before_after_edit_overlapping_read"] += 1
            else:
                earlier_reads.append((name, path, bounds, handle, strings))
    relevant = set()
    for index, row in enumerate(source, 1):
        text = row.text.strip()
        if not text:
            continue
        symbols = tuple(s for s in SYMBOL.findall(text) if len(s) >= 3)
        if not (row.path or row.diagnostic or symbols):
            continue
        location = f"{row.path}:{row.number}" if row.path and row.number else row.path
        for name, path, bounds, _, strings in entries:
            same = same_path(path, row.path)
            if name == "apply_patch" and path and row.path and not same:
                continue
            if same and bounds and (row.number is None or bounds[0] <= row.number <= bounds[1]):
                matches["file_range_references"] += 1
                relevant.add(index)
                break
            if name in EDITS and same and (row.number is None or (len(text) >= 8 and any(text in s for s in strings))
                                            or any(token_in(sym, s) for sym in symbols for s in strings)):
                matches["edit_references"] += 1
                relevant.add(index)
                break
            if any((row.diagnostic and row.diagnostic in s)
                   or any(token_in(sym, s) for sym in symbols)
                   or (location and token_in(location, s)) for s in strings):
                matches["literal_references"] += 1
                relevant.add(index)
                break
        if index not in relevant and any(
            (row.diagnostic and row.diagnostic in s) or any(token_in(sym, s) for sym in symbols)
            or (location and token_in(location, s)) for s in texts
        ):
            matches["prose_references"] += 1
            relevant.add(index)
    return relevant, matches


def pair(value):
    return (isinstance(value, list) and len(value) == 2
            and all(integer(v, 1) for v in value) and value[0] <= value[1])


@dataclass
class View:
    positions: dict
    possible: dict
    candidate_ranks: dict
    file_numbers: dict
    counts: Counter
    unknown_after: int | None = None


# Match jcode_tool_types::strip_ansi_escape_sequences. Work per source
# line so a malformed sequence cannot shift later source coordinates.
_TERMINAL = re.compile(
    r"(?:\x1b\[|\x9b)[^@-~]*(?:[@-~]|$)"
    r"|(?:\x1b[]PX^_]|[\x90\x98\x9d-\x9f])(?:[^\x07\x1b]|\x1b(?!\\))*(?:\x07|\x1b\\|$)"
    r"|\x1b[ -/]*[0-~]?|[\x80-\x9f]"
)


def view(record, raw, raw_sha, raw_size):
    hashes = record.get("line_hashes")
    shown_sha, shown_size = record.get("shown_sha256"), record.get("shown_bytes")
    digest = record.get("digest")
    check(isinstance(hashes, list) and len(hashes) <= 2048 and all(match(HEX, h) for h in hashes)
          and match(HEX, shown_sha) and integer(shown_size) and type(digest) is bool
          and (digest or not hashes), "invalid_view_evidence")
    positions, candidate_ranks, file_numbers, counts = {}, {}, {}, Counter()
    possible = defaultdict(set)
    original_hashes = [sha(text) for text in lines(raw)]
    if shown_sha == raw_sha and shown_size == raw_size:
        check(not digest, "inconsistent_identity_view")
        return View({i: i for i in range(1, len(original_hashes) + 1)}, possible, {}, {}, counts)
    if not digest:
        counts["opaque_changed_view"] += 1
        return View(positions, possible, candidate_ranks, file_numbers, counts, unknown_after=1)
    if "\x1b" in raw or re.search(r"[\x80-\x9f]", raw):
        original_hashes = [sha(_TERMINAL.sub("", text)) for text in lines(raw)]
    indexed = defaultdict(list)
    for i, fingerprint in enumerate(original_hashes, 1):
        indexed[fingerprint].append(i)

    measurement = record.get("measurement")
    decision = measurement.get("decision") if isinstance(measurement, dict) else None
    ranges = decision.get("ranges") if isinstance(decision, dict) else None
    if isinstance(ranges, list) and decision.get("schema") == "context_selection_v1":
        counts["incomplete_selection_map"] += bool(decision.get("map_truncated") or decision.get("incomplete_source"))
        previous_original, previous_shown = 0, 1
        for span in ranges:
            if not isinstance(span, dict):
                counts["invalid_selection_range"] += 1
                continue
            source, shown = span.get("original_lines"), span.get("shown_lines")
            if not pair(source) or source[0] <= previous_original or source[1] > len(original_hashes):
                counts["invalid_selection_range"] += 1
                continue
            first, last = source
            previous_original = last
            if shown is None:
                continue
            if (not pair(shown) or shown[0] <= previous_shown or shown[1] > len(hashes) + 1
                    or shown[1] - shown[0] != last - first):
                counts["invalid_selection_range"] += 1
                continue
            previous_shown = shown[1]
            for src, pos in zip(range(first, last + 1), range(shown[0], shown[1] + 1)):
                if original_hashes[src - 1] == hashes[pos - 2]:
                    positions[src] = pos
                    rank, number = span.get("rank"), span.get("file_line")
                    if src == first and integer(rank, 1):
                        candidate_ranks[src] = rank
                    if src == first and integer(number, 1):
                        file_numbers[src] = number
                else:
                    counts["selection_hash_mismatch"] += 1

    evidence_positions = defaultdict(list)
    used = set(positions.values())
    for pos, fingerprint in enumerate(hashes, 2):
        if pos not in used:
            evidence_positions[fingerprint].append(pos)
    for fingerprint, shown in evidence_positions.items():
        # Repeated source or display fingerprints cannot establish identity and position.
        sources = [src for src in indexed.get(fingerprint, []) if src not in positions]
        if len(sources) == len(shown) == 1:
            positions[sources[0]] = shown[0]
        elif sources:
            counts["ambiguous_display_lines"] += len(shown)
            for src in sources:
                possible[src].update(shown)
    if len(hashes) == 2048:
        counts["possibly_truncated_display_evidence"] += 1
    return View(positions, possible, candidate_ranks, file_numbers, counts,
                unknown_after=len(hashes) + 2 if len(hashes) == 2048 else None)


def measure(source, relevant, exposure):
    counts = Counter(weak_lines=len(relevant), calls_with_weak_lines=bool(relevant))
    if not relevant:
        return counts
    visible, header_positions = [], {}
    for index, row in enumerate(source, 1):
        if row.header and source[row.header - 1].diagnostic is None:
            header_positions[row.header] = exposure.positions.get(row.header)
    previous_headers = sorted(pos for pos in header_positions.values() if pos)
    ranks = []
    for index in relevant:
        pos = exposure.positions.get(index)
        item = source[index - 1]
        if pos is None:
            counts["ambiguous_weak_lines"] += index in exposure.possible or exposure.unknown_after is not None
            continue
        visible.append(pos)
        if (rank := exposure.candidate_ranks.get(index)) is not None:
            ranks.append(rank)
        if item.path:
            counts["visible_weak_path_lines"] += 1
        if item.path and item.number:
            counts["visible_weak_path_file_lines"] += 1
        if index in exposure.file_numbers:
            counts["file_line_metadata_checked"] += 1
            counts["file_line_metadata_correct"] += item.number == exposure.file_numbers[index]
        if item.header is not None:
            counts["headers_required"] += 1
            header = exposure.positions.get(item.header)
            neighbors = previous_headers if item.header in header_positions else []
            if header is None:
                counts["headers_ambiguous" if item.header in exposure.possible else "headers_missing"] += 1
            elif header < pos and not any(header < other < pos for other in neighbors):
                counts["headers_correct"] += 1
            else:
                counts["headers_misordered_or_wrong"] += 1
    counts["visible_weak_lines"] = len(visible)
    counts["calls_with_known_display_rank"] = bool(visible)
    counts["calls_with_known_candidate_rank"] = bool(ranks)
    uncertain = [min(exposure.possible[i]) for i in relevant if i in exposure.possible]
    if exposure.unknown_after is not None and len(visible) != len(relevant):
        uncertain.append(exposure.unknown_after)
    counts["calls_with_unknown_display_rank"] = bool(uncertain)
    counts["display_rr_lower_sum"] = 1 / min(visible) if visible else 0
    counts["display_rr_upper_sum"] = 1 / min(visible + uncertain) if visible or uncertain else 0
    counts["candidate_rr_observed_sum"] = 1 / min(ranks) if ranks else 0
    for k in KS:
        counts[f"visible_at_{k}"] = sum(pos <= k for pos in visible)
    return counts


def serialize(counts):
    report = dict(counts)
    for window in ("next12", "tail"):
        prefix = window + "."
        total = counts[prefix + "weak_lines"]
        calls = counts[prefix + "calls_with_weak_lines"]
        candidates = counts[prefix + "calls_with_known_candidate_rank"]
        report[prefix + "covered_pct"] = 100 * counts[prefix + "visible_weak_lines"] / total if total else None
        for k in KS:
            report[prefix + f"recall_at_{k}_pct_lower"] = 100 * counts[prefix + f"visible_at_{k}"] / total if total else None
        for bound in ("lower", "upper"):
            report[prefix + f"display_mrr_{bound}"] = counts[prefix + f"display_rr_{bound}_sum"] / calls if calls else None
        report[prefix + "candidate_mrr_observed"] = counts[prefix + "candidate_rr_observed_sum"] / candidates if candidates else None
    return report


class SelectionRows:
    def __init__(self, stream, offsets, metadata):
        self.stream = stream
        self.offsets = offsets
        self.metadata = metadata

    def verify_unchanged(self):
        now = os.fstat(self.stream.fileno())
        check((now.st_size, now.st_mtime_ns, now.st_ctime_ns) == self.metadata,
              "selection_changed_during_analysis")

    def __iter__(self):
        return iter(self.offsets)

    def __contains__(self, key):
        return key in self.offsets

    def __len__(self):
        return len(self.offsets)

    def __getitem__(self, key):
        offset = self.offsets[key]
        if offset is None:
            return None
        self.stream.seek(offset)
        return json.loads(self.stream.readline())


def selection_rows(matrix, plan, slot, files):
    run = private_root(run_path(matrix, slot))
    summary = json.loads(private_bytes(run / "summary.json", run))
    check(summary["identity"] == identity(plan, slot), "slot_identity_mismatch")
    fd = os.open(run / "selections.jsonl", os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with ExitStack() as pending:
        stream = pending.enter_context(os.fdopen(fd, "rb"))
        initial = os.fstat(stream.fileno())
        check(stat.S_ISREG(initial.st_mode) and not initial.st_mode & 0o077, "unsafe_selection_file")
        digest = hashlib.sha256()
        offsets, counts = {}, Counter()
        while line := stream.readline():
            offset = stream.tell() - len(line)
            digest.update(line)
            try:
                record = json.loads(line)
                check(isinstance(record, dict) and match(LABEL, record.get("alias"))
                      and match(HEX, record.get("call_sha256")), "invalid_selection_key")
                key = record["alias"], record["call_sha256"]
                if key not in offsets:
                    offsets[key] = offset
                else:
                    counts["duplicate_selection_join_key"] += 2 if offsets[key] is not None else 1
                    offsets[key] = None
            except (ValueError, UnicodeError):
                counts["invalid_selection_record"] += 1
        check(digest.hexdigest() == summary["hashes"]["selections.jsonl"], "selection_file_mismatch")
        files.enter_context(pending.pop_all())
        return SelectionRows(stream, offsets, (initial.st_size, initial.st_mtime_ns, initial.st_ctime_ns)), counts


def comparisons(info):
    slots = {entry["arm"]: slot for slot, entry in info.items()}
    for name, left in slots.items():
        arm = ARMS[name]
        factors = []
        if arm.base in ("C", "D") and arm.rank in ("0", "L"):
            factors.extend(("ranking", rank, arm.semantic, arm.cold)
                           for rank in (("L",) if arm.rank == "0" else ("Q", "H")))
        if not arm.semantic:
            factors.append(("semantic", arm.rank, True, arm.cold))
        if not arm.cold:
            factors.append(("cold", arm.rank, arm.semantic, True))
        for factor, rank, semantic, cold in factors:
            other = type(arm)(arm.base, rank, semantic, cold).name
            if other in slots:
                yield name, other, left, slots[other], factor


def rank_active(record, rank):
    if rank == "0":
        return True
    measurement = record.get("measurement")
    decision = measurement.get("decision") if isinstance(measurement, dict) else None
    return (isinstance(decision, dict) and decision.get("schema") == "context_selection_v1"
            and decision.get("effective") == {"L": "lexical", "Q": "neural", "H": "hybrid"}[rank])


def pair_group():
    return dict(assignments=Counter(), missing={"left": Counter(), "right": Counter()},
                full={"left": Counter(), "right": Counter()},
                paired_changed={"left": Counter(), "right": Counter()},
                paired_activated={"left": Counter(), "right": Counter()})


def add_pairs(pairs, present, valid, missing, sample):
    for left_name, right_name, left, right, factor, groups in pairs:
        if left not in present and right not in present:
            continue
        labels = ("overall", f'tree:{sample["tree"]}') if sample else ("overall",)
        for label in labels:
            group = groups[label]
            assigned = group["assignments"]
            assigned["observed_union_calls"] += 1
            for side, slot in (("left", left), ("right", right)):
                if slot not in valid:
                    reason = missing.get(slot, "no_selection_record")
                    group["missing"][side][reason] += 1
            if left not in valid or right not in valid:
                continue
            left_counts, left_record = valid[left]
            right_counts, right_record = valid[right]
            assigned["valid_intersection_calls"] += 1
            group["full"]["left"].update(left_counts)
            group["full"]["right"].update(right_counts)
            if left_counts["changed_representation"] or right_counts["changed_representation"]:
                assigned["paired_changed_calls"] += 1
                group["paired_changed"]["left"].update(left_counts)
                group["paired_changed"]["right"].update(right_counts)
            if factor != "ranking":
                assigned["activation_unobservable"] += 1
                continue
            left_active = rank_active(left_record, ARMS[left_name].rank)
            right_active = rank_active(right_record, ARMS[right_name].rank)
            assigned["left_activation_unconfirmed"] += not left_active
            assigned["right_activation_unconfirmed"] += not right_active
            if not (left_active and right_active):
                continue
            assigned["paired_activated_calls"] += 1
            group["paired_activated"]["left"].update(left_counts)
            group["paired_activated"]["right"].update(right_counts)


def score(rows, root, samples, buckets, pairs):
    # Share only source evaluation across arms. Each slot owns its view evidence.
    all_calls = defaultdict(set)
    for slot_rows in rows.values():
        for alias, key in slot_rows:
            all_calls[alias].add(key)
    for alias, keys in sorted(all_calls.items()):
        sample = samples.get(alias)
        source_error = None
        if sample is None:
            source_error = "unknown_sample"
        else:
            try:
                files = {file["path"]: file for file in sample["files"]}
                trace = history(root, sample, files)
                call_offsets = [call.at for call in trace.calls]
                prose_offsets = [at for at, _ in trace.text]
            except (OSError, ValueError, TypeError, KeyError, AttributeError):
                source_error = "unavailable_session_events"
        for key in sorted(keys):
            present = {slot: slot_rows[(alias, key)] for slot, slot_rows in rows.items()
                       if (alias, key) in slot_rows}
            try:
                check(source_error is None, source_error)
                check(key in trace.call_ids and key in trace.results, "missing_call_or_result")
                call, result = trace.call_ids[key], trace.results[key]
                check(call is not None and result is not None, "duplicate_call_or_result_id")
                check(result[0] > call.at, "result_before_call")
                check(call.name in TOOLS, "unsupported_tool")
                check(not result[2], "saved_tool_error")
                raw = original(result[1], root, sample["id"], files)
                encoded = raw.encode("utf-8")
                raw_sha, raw_size = sha(encoded), len(encoded)
                source = source_lines(raw, call)
                future = trace.calls[bisect_right(call_offsets, result[0]):]
                prior = trace.calls[:bisect_right(call_offsets, call.at)]
                prose_start = bisect_right(prose_offsets, result[0])
                expected = {}
                for window in ("next12", "tail"):
                    selected = future[:12] if window == "next12" else future
                    stop = selected[-1].at if window == "next12" and len(selected) == 12 else float("inf")
                    # A complete 12-call window remains usable if the archived tail is partial.
                    if trace.incomplete and (window == "tail" or len(selected) < 12):
                        expected[window] = (None, Counter(incomplete_window=1))
                    else:
                        prose_stop = bisect_right(prose_offsets, stop)
                        prose = [text for _, text in trace.text[prose_start:prose_stop]]
                        expected[window] = references(source, selected, prose, prior, raw_sha, call)
                        expected[window][1]["distinct_future_calls"] = len(selected)
                        expected[window][1]["observed_window"] = 1
            except Invalid as err:
                reasons = {slot: str(err) for slot in present}
                for slot, reason in reasons.items():
                    buckets[slot]["exclusions"][reason] += 1
                add_pairs(pairs, present, {}, reasons, sample)
                continue
            except (OSError, ValueError, TypeError, KeyError, AttributeError, OverflowError):
                reasons = dict.fromkeys(present, "unavailable_original")
                for slot in present:
                    buckets[slot]["exclusions"]["unavailable_original"] += 1
                add_pairs(pairs, present, {}, reasons, sample)
                continue

            changed = set()
            validated = []
            reasons, valid = {}, {}
            for slot, record in present.items():
                if record is None:
                    reasons[slot] = "duplicate_selection_join_key"
                    continue
                try:
                    check(record.get("tool") == call.name, "tool_mismatch")
                    check(record.get("original_sha256") == raw_sha
                          and integer(record.get("original_bytes"))
                          and record["original_bytes"] == raw_size, "original_sha_or_length_mismatch")
                    exposure = view(record, raw, raw_sha, raw_size)
                    validated.append((slot, record, exposure))
                    if (record["shown_sha256"], record["shown_bytes"]) != (raw_sha, raw_size):
                        changed.add(slot)
                except Invalid as err:
                    reasons[slot] = str(err)
                    buckets[slot]["exclusions"][str(err)] += 1
            for slot, record, exposure in validated:
                counts = exposure.counts.copy()
                counts["verified_originals"] += 1
                counts["changed_representation"] += slot in changed
                for window, (weak, signal) in expected.items():
                    values = signal.copy()
                    if weak is not None:
                        values.update(measure(source, weak, exposure))
                    counts.update({window + "." + label: n for label, n in values.items()})
                valid[slot] = counts, record
                group = buckets[slot]["groups"]
                for label in ("overall", f"tool:{call.name}", f"tree:{sample['tree']}",
                              f"alias:{alias}", f"task:{sample['tree']}:{alias}"):
                    group[label].update(counts)
                if changed:
                    group["changed_in_any_slot"].update(counts)
                    group[f"changed_in_any_slot:tool:{call.name}"].update(counts)
                if slot in changed:
                    group["changed_here"].update(counts)
                    group[f"changed_here:tool:{call.name}"].update(counts)
            add_pairs(pairs, present, valid, reasons, sample)


def evaluate(manifest_path, matrix_path, evidence_files):
    manifest_path = manifest_path.resolve(strict=True)
    snapshot = private_root(manifest_path.parent / "snapshot")
    manifest_bytes = private_bytes(manifest_path)
    manifest = json.loads(manifest_bytes)
    plan = load_plan(matrix_path)
    check(plan["manifest"]["path"] == str(manifest_path)
          and plan["manifest"]["sha256"] == sha(manifest_bytes), "matrix_manifest_mismatch")
    verify_builds(plan)
    _, _, planned_samples = verify_inputs(plan)
    check("all" in planned_samples, "no_all_slots")
    samples = {sample["alias"]: sample for sample in manifest["sessions"]}
    inputs = dict(
        manifest_sha256=plan["manifest"]["sha256"],
        plan_sha256=private_bytes(matrix_path / SEAL_NAME, matrix_path).decode().strip(),
        builds={name: spec["sha256"] for name, spec in plan["builds"].items()},
        analysis=plan["implementation"],
        scorer_assets_sha256=(plan["scorer"]["assets"] or {}).get("sha256"),
    )
    rows, buckets, info, sources = {}, {}, {}, {}
    for slot in plan["slots"]:
        split = slot["split"]
        if split == "timing":
            continue
        result = complete_run(matrix_path, plan, slot, planned_samples[split])
        if split not in sources:
            sources[split] = parity_inputs(result)
        if split != "all":
            continue
        index = slot["slot"]
        arm = ARMS[slot["arm"]]
        info[index] = dict(slot=index, arm=slot["arm"], mode=arm.mode, ranking=arm.rank,
                           semantic=arm.semantic, cold=arm.cold, status="complete")
        rows[index], exclusions = selection_rows(matrix_path, plan, slot, evidence_files)
        buckets[index] = dict(exclusions=exclusions, groups=defaultdict(Counter))
    check(info, "no_all_slots")
    check(all(source.items() <= sources["all"].items() for source in sources.values()),
          "subset_source_parity_mismatch")
    pairs = [(*pair, defaultdict(pair_group)) for pair in comparisons(info)]
    score(rows, snapshot, samples, buckets, pairs)
    for slot_rows in rows.values():
        slot_rows.verify_unchanged()
    sample_counts = Counter(sample["tree"] for sample in samples.values())
    paired = []
    for left_name, right_name, left, right, factor, groups in pairs:
        groups["overall"]["assignments"]["planned_sessions_per_arm"] = len(samples)
        for tree, n in sample_counts.items():
            groups[f"tree:{tree}"]["assignments"]["planned_sessions_per_arm"] = n
        for group in groups.values():
            for subset in ("full", "paired_changed", "paired_activated"):
                group[subset] = {side: serialize(counts) if counts else {} for side, counts in group[subset].items()}
        paired.append(dict(left=left_name, right=right_name, factor=factor, groups=dict(groups)))
    aggregate = defaultdict(Counter)
    totals = Counter()
    slots = []
    for index, entry in info.items():
        box = buckets[index]
        for label, counts in box["groups"].items():
            aggregate[entry["mode"] + "/" + label].update(counts)
            aggregate["all/" + label].update(counts)
        totals.update(box["exclusions"])
        slots.append(dict(entry, selection_rows=len(rows[index]), exclusions=dict(box["exclusions"]),
                          groups={label: serialize(counts) for label, counts in box["groups"].items()}))
    return dict(schema=1, matrix_protocol=VERSION, label_source="weak_same_session_followup", inputs=inputs,
                methods=dict(
                    next12="Up to 12 distinct later tool calls after the result, and prose through the last call or session end.",
                    tail="Remaining recorded calls and assistant or user prose in the same session.",
                    weak_lines="Exact original lines with explicit file or range access, matching edit or symbol values, or a literal diagnostic reference.",
                    rank="One-based rendered line position including generated lines. Candidate rank is reported separately on observed ranks.",
                    coverage="Exact observed matches divided by weak lines. Ambiguous duplicates and opaque views lack exact ranks.",
                    changed_in_any_slot="Descriptive per-arm slice. For comparisons use paired_changed, which requires verified evidence in both arms and a changed view in either.",
                    paired="Pair denominators use the observed union and verified intersection. Calls absent from both selections are uncounted.",
                    activation="Conditional ranking estimates require recorded effective ranking on both ranked arms. Semantic and cold activation require separate real wire campaigns. Conditional estimates are descriptive.",
                    aggregation="Call-weighted arm observations. Tree and task labels are manifest aliases. A task is a tree and session pair.",
                    repeats="Exact command string equality and recorded read calls. Overlap counts a later read after a same-path edit with an intersecting preceding pre-edit read.",
                ), exclusions=dict(totals), slots=slots, pairs=paired,
                groups={label: serialize(counts) for label, counts in aggregate.items()})


def write_report(out, report):
    out = out.parent.resolve() / out.name
    check(out.resolve() == out and not any((p / ".git").exists() for p in (out, *out.parents)),
          "unsafe_output_directory")
    out.mkdir(mode=0o700, parents=True, exist_ok=True)
    private_root(out)
    check(stat.S_IMODE(out.stat().st_mode) == 0o700, "output_directory_mode")
    fd, temporary = tempfile.mkstemp(prefix=".quality-", dir=out)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as stream:
            json.dump(report, stream, sort_keys=True, indent=2, allow_nan=False)
            stream.write("\n")
        os.replace(temporary, out / "quality.json")
    finally:
        Path(temporary).unlink(missing_ok=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for option in ("manifest", "matrix", "out"):
        parser.add_argument("--" + option, type=Path, required=True)
    args = parser.parse_args()
    os.umask(0o077)
    try:
        matrix = private_root(args.matrix)
        out = args.out.parent.resolve() / args.out.name
        corpus = args.manifest.resolve().parent
        check(not out.is_relative_to(matrix) and not out.is_relative_to(corpus / "snapshot")
              and out != corpus, "output_overlaps_input")
        with campaign_lock(matrix), ExitStack() as evidence_files:
            report = evaluate(args.manifest, matrix, evidence_files)
            write_report(out, report)
    except Invalid as err:
        print(f"quality: {err}", file=sys.stderr)
        return 2
    except (OSError, ValueError, TypeError, KeyError, AttributeError, OverflowError):
        print("quality: invalid or unavailable private input", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
