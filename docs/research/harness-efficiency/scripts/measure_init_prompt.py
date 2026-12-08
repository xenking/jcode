#!/usr/bin/env python3
"""Measure captured init requests and check the lean prompt wire contract."""

import argparse
import json
from pathlib import Path
import re

from capture_init_prompt import MAIN, ROUTES, WORKER

SLOTS = [(route, role) for route in ROUTES for role in ("main", "task")]
SECTIONS = {
    "## Identity": "Identity",
    "## Autonomy and persistence": "Autonomy and persistence",
    "## Coding": "Coding",
    "## Tool selection": "Common tool selection",
    "## Dont": "Constraints",
    "## Constraints": "Constraints",
    "# Tool calls": "Previous Code Mode module",
    "# Tool workflow": "Family tool workflow",
    "# Mermaid": "Mermaid",
    "# Agent profile: task": "Task profile",
    "# Project Instructions (AGENTS.md)": "Project instructions",
    "# Global Instructions (~/AGENTS.md)": "Global instructions",
    "# Available Skills": "Skill catalog",
}
SECTION_RE = re.compile(r"^(?:" + "|".join(map(re.escape, SECTIONS)) + r")$", re.MULTILINE)
NATIVE = "Emit independent tool calls in one response."
OPENAI = ("Search code and outline files with `agentgrep`.", "Use Code Mode for 5+ calls", "Use `batch` for independent calls", "Prefer `apply_patch` for multi-hunk edits.")
DESCRIPTION_ONLY = {
    "agentgrep", "applet", "apply_patch", "bg", "browser", "calendar", "conversation_search",
    "edit", "gmail", "jcode_docs", "load_tools", "macos_computer_use", "maintainer_feedback",
    "mcp", "memory", "panel", "rollout_wait", "session_search", "webfetch", "write",
}


def size(text):
    return len(text.encode("utf-8"))


def skip_ws(raw, index):
    while index < len(raw) and raw[index].isspace():
        index += 1
    return index


def elements(raw, *, object_members=False):
    """Yield (key or index, decoded value, exact value slice of raw JSON)."""
    decoder = json.JSONDecoder()
    index = skip_ws(raw, 1)
    number = 0
    while raw[index] not in "]}":
        if object_members:
            key, index = decoder.raw_decode(raw, index)
            index = skip_ws(raw, skip_ws(raw, index) + 1)
        else:
            key = number
        start = index
        value, index = decoder.raw_decode(raw, index)
        yield key, value, raw[start:index]
        number += 1
        index = skip_ws(raw, index)
        if raw[index] == ",":
            index = skip_ws(raw, index + 1)


def text_blocks(content):
    if isinstance(content, str):
        return [content]
    return [block["text"] for block in content if "text" in block]


def static_system(request):
    if "instructions" in request:
        return request["instructions"]
    if "system" in request:
        return "".join(text_blocks(request["system"]))
    return "".join(text for message in request["messages"] if message["role"] == "system"
                   for text in text_blocks(message["content"]))


def strip_annotations(value):
    if isinstance(value, dict):
        return {key: strip_annotations(child) for key, child in value.items()
                if key != "description" or not isinstance(child, str)}
    if isinstance(value, list):
        return [strip_annotations(child) for child in value]
    return value


def snapshot(directory, route, role):
    path = directory / f"{route}.{role}.json"
    raw = path.read_bytes()
    decoded = raw.decode("utf-8")
    fields = {key: (value, span) for key, value, span in elements(decoded, object_members=True)}
    request = {key: value for key, (value, _) in fields.items()}
    assert request["model"] == ROUTES[route], (path, request["model"])
    system = static_system(request)
    markers = list(SECTION_RE.finditer(system))
    assert markers and markers[0].start() == 0, path
    sections = {SECTIONS[marker[0]]: system[marker.start():next_marker.start() if next_marker else None]
                for marker, next_marker in zip(markers, [*markers[1:], None])}
    assert "".join(sections.values()) == system, path
    assert ("Task profile" in sections) == (role == "task"), path
    tools = {}
    for _, tool, span in elements(fields["tools"][1]):
        name = tool.get("function", tool).get("name", tool.get("type"))
        assert name not in tools, (path, name)
        tools[name] = (size(span), tool)
    history_key = "input" if "input" in request else "messages"
    history = request[history_key]
    user = [text for message in history if message.get("role") == "user" for text in text_blocks(message["content"])]
    session, initial = user
    goal, _, lane = initial.partition("\n\nAuthoritative assigned todo lane:")
    assert (MAIN if role == "main" else WORKER) in goal, (path, goal)
    assert ("# Session Context" in session) and ((role == "task") == bool(lane)), path
    raw_fields = ["tools", history_key] + (["system"] if "system" in request else ["instructions"] if "instructions" in request else [])
    totals = {
        "Static system": size(system), "Tools array": size(fields["tools"][1]),
        "Session Context": size(session), "Timestamp + initial user prompt": size(goal),
        "Version line within Session Context": size(re.search(r"(?m)^Jcode version: .+$", session)[0]),
        "Worker lane in initial history": size(initial[len(goal):]),
        "Raw input/messages": size(fields[history_key][1]),
        "Raw separate system property value": sum(size(fields[key][1]) for key in ("system", "instructions") if key in fields),
        "Other wire (keys, transport options, JSON punctuation)": len(raw) - sum(size(fields[key][1]) for key in raw_fields),
        "HTTP body": len(raw),
    }
    return request, sections, tools, totals


def skill_names(catalog):
    return {line[2:].split(": ")[0].removeprefix("`/").split(" `")[0]
            for line in catalog.splitlines() if line.startswith("- ")}


def verify(before, after, after_dir, before_dir):
    for (route, role), (request, sections, tools, _) in after.items():
        previous_request, previous_sections, previous_tools, _ = before[route, role]
        assert tools.keys() == previous_tools.keys(), (route, role, tools.keys() ^ previous_tools.keys())
        for name in tools.keys() & DESCRIPTION_ONLY:
            assert strip_annotations(tools[name][1]) == strip_annotations(previous_tools[name][1]), (route, role, name)
        for name in tools.keys() - DESCRIPTION_ONLY:
            assert tools[name] == previous_tools[name], (route, role, name)
        assert sections["Project instructions"] == previous_sections["Project instructions"], (route, role)
        assert sections["Global instructions"] == previous_sections["Global instructions"], (route, role)
        assert "github.com/1jehuang/jcode" not in sections["Identity"], (route, role)
        catalog = sections["Skill catalog"]
        assert size(catalog) <= 6144, (route, role)
        assert skill_names(catalog) == skill_names(previous_sections["Skill catalog"]), (route, role)
        workflow = sections["Family tool workflow"]
        assert (NATIVE in workflow) == (route != "openai-api"), (route, role)
        assert all((line in workflow) == (route == "openai-api") for line in OPENAI), (route, role)
        if role == "main":
            for directory, first in [(before_dir, previous_request), (after_dir, request)]:
                continuation = json.loads((directory / f"{route}.continuation.json").read_bytes())
                assert static_system(continuation) == static_system(first), (directory, route)
                assert continuation["tools"] == first["tools"], (directory, route)


def tables(before, after=None):
    def pair(old, new):
        if old is None:
            return "n/a"
        return f"{old:,} → {new:,}" if new is not None else f"{old:,}"

    def table(heading, keys, extract):
        print(f"\n### {heading}\n")
        names = [f"{route} {role}" for route, role in SLOTS]
        print("| Section / schema | " + " | ".join(names) + " |")
        print("|---|" + "---:|" * len(SLOTS))
        for key in keys:
            values = [pair(extract(before[slot], key), extract(after[slot], key) if after else None) for slot in SLOTS]
            print(f"| {key} | " + " | ".join(values) + " |")

    table("Request and history (measured wire bytes)", next(iter(before.values()))[3], lambda row, key: row[3][key])
    table("Static sections (decoded measured wire bytes)", dict.fromkeys(SECTIONS.values()), lambda row, key: size(row[1].get(key, "")))
    names = set().union(*(row[2] for row in before.values()))
    table("Owned individual schemas (raw measured wire bytes)", sorted(names & DESCRIPTION_ONLY), lambda row, key: row[2].get(key, (None,))[0])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("before", type=Path)
    parser.add_argument("after", type=Path, nargs="?")
    options = parser.parse_args()
    before = {slot: snapshot(options.before, *slot) for slot in SLOTS}
    after = None
    if options.after:
        after = {slot: snapshot(options.after, *slot) for slot in SLOTS}
        verify(before, after, options.after, options.before)
    tables(before, after)


if __name__ == "__main__":
    main()
