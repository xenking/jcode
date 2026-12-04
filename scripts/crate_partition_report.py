#!/usr/bin/env python3
"""Price top-level Rust module splits against the workspace rebuild graph.

Example: python3 scripts/crate_partition_report.py \
    --split jcode-base jcode-base-gateway=gateway --json

Use --module-scc CRATE (repeatable) to report cyclic top-level module
components and each internal edge's source sites. This view counts explicit
crate-root paths in owned module files, including conditional and test code.
--production excludes test-only items and their external module files.
It does not resolve names through aliases, relative paths, or macros.

By default, route module references to their proposed owners and replace
workspace root glob re-exports with direct imports. --keep-facades instead
keeps those edges and makes each original crate re-export its pieces. --cut
FROM:TO prices the graph after a proposed dependency inversion. Neither mode
resolves Rust names or proves the projected Cargo graph will compile.
"""

from __future__ import annotations

import argparse
from bisect import bisect_right
from collections import Counter, defaultdict, deque
from dataclasses import dataclass, field
from functools import lru_cache
import json
import os
from pathlib import Path
from random import Random
import re
import subprocess

ROOT = Path(__file__).resolve().parents[1]
MODULE = re.compile(r"^(?:pub(?:\([^\n)]*\))?\s+)?mod\s+(\w+)\s*[;{]", re.M)
PATH_ATTR = re.compile(r'^\s*#\[path\s*=\s*"([^"]+)"\]\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+\w+\s*;', re.M)
LITERAL = re.compile(
    r'//[^\n]*|/\*|\b(?:br|cr|r)(?P<fence>\#*)".*?"(?P=fence)'
    r'|(?:[bc])?"(?:\\.|[^"\\])*"|b?\'(?:\\(?:u\{[\da-fA-F_]+\}|x[\da-fA-F]{2}|.)|[^\'\\\n])\'',
    re.S,
)
COMMENT_MARK = re.compile(r"/\*|\*/")
USE = re.compile(r"\b(pub\s+)?use\s+([^;]+);")
USE_TOKEN = re.compile(r"\w+|::|[{},*]")
INLINE = re.compile(r"(?<![\w:])(crate|jcode_\w+)\s*::\s*(\w+)")
ATTRS = r"(?:#\[[^\]\n]*\]\s*)"
TEST_ATTR = re.compile(
    r'#\[\s*(?:cfg\(\s*(?:test|feature\s*=\s*"test-support"|'
    r'any\(\s*test\s*,\s*feature\s*=\s*"test-support"\s*\))\s*\)|(?:tokio::)?test)\s*\]'
)
TEST_ITEM = re.compile(
    rf"({ATTRS}+)(?:pub(?:\([^)]*\))?\s+)?(?:async\s+|unsafe\s+|const\s+)*"
    r"(mod|fn|impl|use|struct|enum|type|const|static|trait)\b"
)
DELIMITER = re.compile(r"[(){}\[\];]")
MOD_FILE = re.compile(rf"(?m)^\s*({ATTRS}*)(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;")
MOD_PATH = re.compile(r'#\[\s*path\s*=\s*"([^"]+)"\s*\]')
INCLUDE_FILE = re.compile(r'(?m)^\s*include!\(\s*"([^"\n]+)"\s*\)\s*;')


def whitespace(text):
    return re.sub(r"[^\n]", " ", text)


def mask_literals(source):
    parts = []
    offset = 0
    while match := LITERAL.search(source, offset):
        parts.append(source[offset:match.start()])
        end = match.end()
        if match[0] == "/*":
            depth = 1
            while depth and (mark := COMMENT_MARK.search(source, end)):
                depth += 1 if mark[0] == "/*" else -1
                end = mark.end()
            if depth:
                end = len(source)
        parts.append(whitespace(source[match.start():end]))
        offset = end
    return "".join(parts) + source[offset:]


def without_test_items(source):
    code = mask_literals(source)
    if re.match(r"\s*#!\[\s*cfg\s*\(\s*test\s*\)\s*\]", code):
        return whitespace(source)
    parts = []
    offset = 0
    for match in TEST_ITEM.finditer(code):
        attrs = source[match.start(1):match.end(1)]
        if match.start() < offset or not TEST_ATTR.search(attrs):
            continue
        depth = 0
        block_item = match[2] not in {"use", "const", "static", "type"}
        for token in DELIMITER.finditer(code, match.end()):
            value = token[0]
            depth += (value in "([{") - (value in ")]}")
            if depth < 0:
                break
            if depth == 0 and (value == ";" or (value == "}" and block_item)):
                parts.extend((source[offset:match.start()], whitespace(source[match.start():token.end()])))
                offset = token.end()
                break
    return "".join(parts) + source[offset:]


def declared_module_files(files):
    lib = Path("src/lib.rs")
    seen = {lib}
    pending = [lib]
    while pending:
        path = pending.pop()
        source = files.get(path, "")
        directory = path.parent if path.name in {"lib.rs", "mod.rs"} else path.with_suffix("")
        code = mask_literals(source)
        targets = [path.parent / match[1] for match in INCLUDE_FILE.finditer(source)
                   if code[match.start():match.start(1)].lstrip().startswith("include!(")]
        for match in MOD_FILE.finditer(code):
            explicit = MOD_PATH.search(source[match.start(1):match.end(1)])
            if explicit:
                targets.append(path.parent / explicit[1])
            else:
                targets.extend((directory / f"{match[2]}.rs", directory / match[2] / "mod.rs"))
        for target in targets:
            target = Path(os.path.normpath(target))
            if target in files and target not in seen:
                seen.add(target)
                pending.append(target)
    return seen


def use_paths(tree):
    """Return flattened import leaves, including grouped and aliased paths."""
    tokens = iter(USE_TOKEN.findall(tree))
    token = next(tokens, None)

    def paths(prefix):
        nonlocal token
        while token == "::":
            token = next(tokens, None)
        if token == "{":
            token = next(tokens, None)
            while token not in (None, "}"):
                yield from paths(prefix)
                if token != ",":
                    break
                token = next(tokens, None)
            if token == "}":
                token = next(tokens, None)
        elif token is not None:
            path = prefix + [token]
            token = next(tokens, None)
            if token == "::":
                yield from paths(path)
            else:
                if token == "as":
                    next(tokens, None)
                    token = next(tokens, None)
                yield path

    return list(paths([]))


def references(source, is_lib):
    code = mask_literals(source)
    newlines = [m.start() for m in re.finditer("\n", code)]
    parts = []
    offset = 0
    for match in USE.finditer(code):
        line = bisect_right(newlines, match.start()) + 1
        column_zero = match.start() == 0 or code[match.start() - 1] == "\n"
        for path in use_paths(match[2]):
            head = path[1] if len(path) > 1 else None
            glob = is_lib and column_zero and bool(match[1]) and len(path) == 2 and head == "*"
            yield path[0], head, line, glob
        parts.extend((code[offset:match.start()], whitespace(match[0])))
        offset = match.end()
    for match in INLINE.finditer("".join(parts) + code[offset:]):
        yield match[1], match[2], bisect_right(newlines, match.start()) + 1, False


@dataclass
class Package:
    root: Path
    aliases: dict[str, str]
    files: dict[Path, str]
    modules: set[str]
    owners: dict[Path, str]
    refs: dict[Path, list[tuple]]
    globs: set[str]

    @property
    def deps(self):
        return set(self.aliases.values())


def module_owners(files, modules):
    owners = {}
    for path in files:
        if len(path.parts) >= 2 and path.parts[0] == "src":
            name = path.parts[1].removesuffix(".rs")
            if name in modules:
                owners[path] = name
    pending = list(owners)
    while pending:
        path = pending.pop()
        for relative in PATH_ATTR.findall(files[path]):
            target = path.parent / relative
            if target in files and target not in owners:
                owners[target] = owners[path]
                pending.append(target)
    return owners


def packages(only=None, metadata=None):
    meta = metadata if metadata is not None else json.loads(subprocess.check_output(
        ["cargo", "metadata", "--format-version", "1", "--no-deps", "--offline"],
        cwd=ROOT, stderr=subprocess.DEVNULL,
    ))
    members = set(meta["workspace_members"])
    entries = {p["name"]: p for p in meta["packages"] if p["id"] in members}
    roots = {name: Path(p["manifest_path"]).parent for name, p in entries.items()}
    paths = defaultdict(list)
    # Follow crate_graph_report's LOC convention, including tests and build.rs.
    for parent, dirs, files in os.walk(ROOT):
        dirs.sort()
        dirs[:] = [d for d in dirs if d not in {"target", ".git", "node_modules"}]
        for basename in sorted(files):
            if basename.endswith(".rs"):
                path = Path(parent) / basename
                paths[parent].append(path)
    by_root = {p: n for n, p in roots.items()}
    rust = defaultdict(dict)
    for parent, files in paths.items():
        parent = Path(parent)
        owner = next((p for p in (parent, *parent.parents) if p in by_root), None)
        if owner is not None and (only is None or by_root[owner] in only):
            rust[by_root[owner]].update({p.relative_to(owner): p.read_text(errors="replace") for p in files})
    lib = Path("src/lib.rs")
    output = {}
    for name, p in entries.items():
        if only is not None and name not in only:
            continue
        aliases = {
            (d["rename"] or d["name"]).replace("-", "_"): d["name"]
            for d in p["dependencies"] if d["name"] in entries and d["kind"] in (None, "build")
        }
        files = rust[name]
        modules = set(MODULE.findall(mask_literals(files.get(lib, ""))))
        refs = {path: list(references(text, path == lib)) for path, text in files.items()}
        globs = {aliases[root] for root, _, _, glob in refs.get(lib, []) if glob and root in aliases}
        output[name] = Package(roots[name], aliases, files, modules, module_owners(files, modules), refs, globs)
    return output


@dataclass
class Edge:
    count: int = 0
    examples: list[str] = field(default_factory=list)

    def add(self, site):
        self.count += 1
        if len(self.examples) < 3 and site not in self.examples:
            self.examples.append(site)


def reachable(graph, start):
    seen = {start}
    pending = [start]
    while pending:
        for name in sorted(graph[pending.pop()] - seen):
            seen.add(name)
            pending.append(name)
    return seen


def cyclic_components(closure):
    cycles = []
    pending = set(closure)
    for name in sorted(closure):
        if name not in pending:
            continue
        component = sorted(other for other in closure[name] if name in closure[other])
        pending.difference_update(component)
        if len(component) > 1:
            cycles.append(component)
    return sorted(cycles, key=lambda component: (-len(component), component))


def module_edges(name, pkg, production=False):
    """Explicit source references between distinct top-level modules of one crate."""
    edges = defaultdict(set)
    local_roots = {"crate", name.replace("-", "_")}
    refs = pkg.refs
    if production:
        files = {path: without_test_items(text) for path, text in pkg.files.items()}
        test_files = declared_module_files(pkg.files) - declared_module_files(files)
        refs = {path: list(references(files[path], False)) for path in pkg.owners if path not in test_files}
    for file, source in pkg.owners.items():
        for root, target, line, _ in refs.get(file, ()):
            if root in local_roots and target in pkg.modules and source != target:
                edges[source, target].add(f"{(pkg.root / file).relative_to(ROOT)}:{line}")
    return edges


def module_cycles(name, pkg, with_feedback=False, production=False):
    edges = module_edges(name, pkg, production=production)
    graph = {module: set() for module in pkg.modules}
    for source, target in edges:
        graph[source].add(target)
    cycles = cyclic_components({module: reachable(graph, module) for module in graph})
    report = [
        {"modules": component, "edges": {
            f"{source}:{target}": sorted(sites)
            for (source, target), sites in sorted(edges.items())
            if source in component and target in component
        }}
        for component in cycles
    ]
    if with_feedback:
        for component in report:
            component["feedback"] = feedback_edges(component["modules"], component["edges"])
    return report


def exact_order(weights):
    """At each subset, choose its last vertex and pay for its edges to the rest."""
    last = [None] * (1 << len(weights))
    cost = [0] * len(last)
    for mask in range(1, len(last)):
        best = None
        remaining = mask
        while remaining:
            bit = remaining & -remaining
            node = bit.bit_length() - 1
            prefix = mask ^ bit
            candidate = (cost[prefix] + sum(weight for target, weight in weights[node].items()
                                             if prefix & (1 << target)), node)
            if best is None or candidate < best:
                best = candidate
            remaining ^= bit
        cost[mask], last[mask] = best

    order = []
    mask = len(last) - 1
    while mask:
        order.append(last[mask])
        mask ^= 1 << last[mask]
    return order[::-1]


def greedy_order(weights):
    """Try stable alternative starting orders, then move one vertex at a time."""
    size = len(weights)
    balance = [[weights[s].get(t, 0) - weights[t].get(s, 0) for t in range(size)] for s in range(size)]

    def improve(order):
        while True:
            best = (0, 0, 0)
            for i, node in enumerate(order):
                delta = 0
                for j in range(i - 1, -1, -1):
                    delta -= balance[node][order[j]]
                    best = min(best, (delta, i, j))
                delta = 0
                for j in range(i + 1, size):
                    delta += balance[node][order[j]]
                    best = min(best, (delta, i, j))
            if best[0] == 0:
                return order
            _, i, j = best
            order.insert(j, order.pop(i))

    def cost(order):
        position = {node: i for i, node in enumerate(order)}
        return sum(weight for source, targets in enumerate(weights) for target, weight in targets.items()
                   if position[source] > position[target])

    seed = sorted(range(size), key=lambda node: (-sum(balance[node]), node))
    random = Random(0)
    best = improve(seed)
    for _ in range(size * 2):
        candidate = list(range(size))
        random.shuffle(candidate)
        best = min(best, improve(candidate), key=lambda order: (cost(order), order))
    return best


def disjoint_cycle_count(weights):
    """Pack edge-disjoint shortest cycles for a lower bound on the number of cuts."""
    graph = [dict.fromkeys(sorted(targets)) for targets in weights]
    count = 0
    while True:
        shortest = None
        for root in range(len(graph)):
            paths = deque([(root,)])
            seen = {root}
            while paths:
                path = paths.popleft()
                if shortest is not None and len(path) >= len(shortest):
                    break
                for target in graph[path[-1]]:
                    if target == root:
                        shortest = path
                        paths.clear()
                        break
                    if target not in seen:
                        seen.add(target)
                        paths.append((*path, target))
        if shortest is None:
            return count
        for source, target in zip(shortest, (*shortest[1:], shortest[0])):
            del graph[source][target]
        count += 1


def feedback_edges(modules, edges):
    """Minimize edge count first and source-site count second for an acyclic order."""
    index = {module: i for i, module in enumerate(modules)}
    edge_weight = 1 + sum(map(len, edges.values()))
    weights = [{} for _ in modules]
    for edge, sites in edges.items():
        source, target = edge.split(":")
        weights[index[source]][index[target]] = edge_weight + len(sites)
    exact = len(modules) <= 16
    nodes = exact_order(weights) if exact else greedy_order(weights)
    position = {modules[node]: i for i, node in enumerate(nodes)}
    cuts = {}
    for edge, sites in sorted(edges.items(), key=lambda item: (len(item[1]), item[0])):
        source, target = edge.split(":")
        if position[source] > position[target]:
            cuts[edge] = len(sites)
    bound = len(cuts) if exact else disjoint_cycle_count(weights)
    return {"method": "exact" if exact else "greedy", "lower_bound": bound,
            "edge_count": len(cuts), "site_count": sum(cuts.values()), "cuts": cuts}


def metrics(loc, graph):
    closure = {n: reachable(graph, n) for n in graph}
    total = sum(loc.values())
    shares = {n: round(100 * sum(loc[p] for p in graph if n in closure[p]) / total, 1) for n in graph}
    mean = sum(loc[n] * shares[n] for n in graph) / total
    return round(mean, 3), shares, cyclic_components(closure)


def estimate(pkgs, partitions, cuts, keep_facades):
    affected = set(partitions)
    while extra := {n for n, p in pkgs.items() if p.globs & affected} - affected:
        affected.update(extra)

    @lru_cache(maxsize=None)
    def resolve(name, module, visited=frozenset()):
        if module in pkgs[name].modules:
            return [(name, module)]
        if module in (None, "*", "self") or name in visited:
            return []
        return [pair for p in sorted(pkgs[name].globs) for pair in resolve(p, module, visited | {name})]

    def owner(name, module):
        return partitions.get(name, {}).get(module, name)

    baseline_loc = {n: sum(len(text.splitlines()) for text in p.files.values()) for n, p in pkgs.items()}
    baseline_mean, _, _ = metrics(baseline_loc, {n: p.deps for n, p in pkgs.items()})
    loc = dict.fromkeys(set(pkgs) | {s for mapping in partitions.values() for s in mapping.values()}, 0)
    edges = defaultdict(Edge)

    def edge(source, target, reason):
        if source != target:
            edges[source, target].add(reason)

    moved = Counter()
    edit_files = defaultdict(set)
    edit_sites = Counter()
    inventory = defaultdict(Counter)
    module_edges = defaultdict(Counter)
    unknown = []
    for name, pkg in sorted(pkgs.items()):
        seen_deps = set()
        for file, text in pkg.files.items():
            module = pkg.owners.get(file)
            source = owner(name, module)
            lines = len(text.splitlines())
            loc[source] += lines
            if name in partitions:
                inventory[name][module or "(crate root, tests, build)"] += lines
            if source != name:
                moved[source] += 1
            for root, head, line, glob in pkg.refs[file]:
                local = root in ("crate", name.replace("-", "_"))
                dep = name if local else pkg.aliases.get(root)
                if dep is None:
                    continue
                seen_deps.add(dep)
                if glob and dep in affected and not keep_facades:
                    continue
                found = resolve(dep, head)
                if name in partitions and module:
                    for p, m in found:
                        if local and (name, module) != (p, m):
                            module_edges[name][f"{module} -> {p}::{m}"] += 1
                    if not local:
                        module_edges[name][f"{module} -> {dep}"] += 1
                targets = {owner(p, m) for p, m in found} or {dep}
                if keep_facades and dep != name:
                    targets = {dep}
                site = f"{(pkg.root / file).relative_to(ROOT)}:{line} ({root}::{head})"
                for target in sorted(targets):
                    edge(source, target, site)
                if targets != ({source} if local else {dep}):
                    for piece in {source, *targets} - pkgs.keys():
                        edit_files[piece].add((name, file))
                        edit_sites[piece] += 1
        for dep in sorted(pkg.deps):
            if name not in partitions and (keep_facades or dep not in affected):
                edge(name, dep, "Cargo.toml (unchanged)")
            elif dep not in seen_deps:
                edge(name, dep, "Cargo.toml (no mapped source reference)")
                unknown.append(f"{name}:{dep}")
    if keep_facades:
        for name, mapping in partitions.items():
            for piece in sorted(set(mapping.values())):
                edge(name, piece, "proposed compatibility re-export")
    removed = {}
    for cut in cuts:
        if len(pair := tuple(cut.split(":"))) != 2 or pair not in edges:
            raise ValueError(f"no projected edge {cut!r} to cut (expected FROM:TO)")
        removed[cut] = vars(edges.pop(pair))
    graph = {n: set() for n in loc}
    for source, target in edges:
        graph[source].add(target)
    mean, shares, cycles = metrics(loc, graph)
    return {
        "baseline_mean_pct": baseline_mean,
        "projected_mean_pct": mean,
        "acyclic": not cycles,
        "facades": "retained" if keep_facades else "direct module imports",
        "pieces": {n: {"loc": loc[n], "rebuild_pct": shares[n], "moved_files": moved[n],
                       "path_files": len(edit_files[n]), "path_sites": edit_sites[n]}
                   for n in sorted(set(partitions) | {s for m in partitions.values() for s in m.values()})},
        "cycles": [{f"{s}:{t}": vars(e) for (s, t), e in sorted(edges.items()) if s in c and t in c}
                   for c in cycles],
        "hypothetical_cuts": removed,
        "unattributed_manifest_edges": unknown,
        "modules": {n: dict(inventory[n]) for n in sorted(inventory)},
        "module_edges": {n: dict(module_edges[n]) for n in sorted(module_edges)},
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--split", action="append", nargs=2, default=[], metavar=("CRATE", "PIECE=MODULE,..."))
    parser.add_argument("--singletons", action="append", default=[], metavar="CRATE",
                        help="model one piece per top-level module, then report the cycles")
    parser.add_argument("--module-scc", action="append", default=[], metavar="CRATE",
                        help="report actual intra-crate source cycles, including cfg and test code")
    parser.add_argument("--feedback-edges", action="store_true",
                        help="with --module-scc, price cuts that make each component acyclic")
    parser.add_argument("--production", action="store_true",
                        help="with --module-scc, exclude test-only Rust items")
    parser.add_argument("--cut", action="append", metavar="FROM:TO", default=[])
    parser.add_argument("--keep-facades", action="store_true")
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args()
    if args.module_scc:
        if args.split or args.singletons or args.cut or args.keep_facades:
            parser.error("--module-scc cannot be combined with partition options")
        pkgs = packages(set(args.module_scc))
        for name in args.module_scc:
            if name not in pkgs or not pkgs[name].modules:
                parser.error(f"no top-level modules found for {name}")
        report = {name: module_cycles(name, pkg, args.feedback_edges, args.production)
                  for name, pkg in pkgs.items()}
        if args.json:
            print(json.dumps(report, indent=2, sort_keys=True))
        else:
            for name, cycles in sorted(report.items()):
                print(f"{name}: {len(cycles)} cyclic SCCs")
                for component in cycles:
                    modules, edges = component["modules"], component["edges"]
                    print(f"  {len(modules)} modules, {len(edges)} cycle edges: {', '.join(modules)}")
                    if args.feedback_edges:
                        plan = component["feedback"]
                        print(f"    Feedback set: {plan['edge_count']} edges, {plan['site_count']} sites "
                              f"({plan['method']}, lower bound {plan['lower_bound']})")
                        for edge, count in plan["cuts"].items():
                            print(f"      {edge.replace(':', ' -> ')}: {count} sites")
                    for edge, sites in edges.items():
                        print(f"    {edge.replace(':', ' -> ')}:")
                        print("\n".join(f"      {site}" for site in sites))
        return
    if args.feedback_edges or args.production:
        parser.error("--feedback-edges and --production require --module-scc")
    if not args.split and not args.singletons:
        parser.error("specify --split, --singletons, or --module-scc")
    pkgs = packages()
    partitions = defaultdict(dict)
    names = set(pkgs)
    groups = list(args.split)
    for name in args.singletons:
        if name not in pkgs or not pkgs[name].modules:
            parser.error(f"no top-level modules found for {name}")
        groups += [(name, f"{name}-{m.replace('_', '-')}={m}") for m in sorted(pkgs[name].modules)]
    for name, group in groups:
        piece, _, modules = group.partition("=")
        modules = modules.split(",")
        if name not in pkgs or not re.fullmatch(r"[a-z][a-z0-9-]*", piece) or piece in names:
            parser.error(f"invalid crate or duplicate piece: {name} {group}")
        for module in modules:
            if module not in pkgs[name].modules or module in partitions[name]:
                parser.error(f"unknown or previously assigned module: {name}::{module}")
            partitions[name][module] = piece
        names.add(piece)
    try:
        report = estimate(pkgs, partitions, args.cut, args.keep_facades)
    except ValueError as error:
        parser.error(str(error))
    if args.json:
        print(json.dumps(report, indent=2))
    else:
        note = "" if report["acyclic"] else " (cycles coalesced, not buildable as proposed)"
        print(f"Mean {report['baseline_mean_pct']:.3f}% -> {report['projected_mean_pct']:.3f}%{note}")
        for name, row in report["pieces"].items():
            print(f"{name:32} {row['loc']:7d} LOC {row['rebuild_pct']:5.1f}% rebuild, "
                  f"{row['moved_files']} moved files, {row['path_sites']} path sites in {row['path_files']} files")
        for cycle in report["cycles"]:
            print("Cycle edges:")
            for edge, detail in cycle.items():
                print(f"  {edge} ({detail['count']})  {', '.join(detail['examples'])}")


if __name__ == "__main__":
    main()
