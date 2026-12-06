#!/usr/bin/env python3
"""Workspace crate coupling report.

For every workspace crate: own Rust LOC, transitive workspace dependencies,
reverse dependencies, and the share of workspace LOC that must be recompiled
when the crate changes (the crate plus everything that depends on it).

Headline number: LOC-weighted mean rebuild share. It answers "an average edited
line forces how much of the workspace to recompile". 100% means one monolith.

Usage: crate_graph_report.py [--json] [--top N] [--max-mean PCT]
Run from the workspace root. Uses `cargo metadata --no-deps --offline`.
"""
import argparse
import collections
import json
import os
import subprocess
import sys


def own_loc(root, nested):
    total = 0
    for dirpath, dirnames, files in os.walk(root):
        dirnames[:] = [
            d for d in dirnames
            if d not in ("target", ".git", "node_modules")
            and os.path.join(dirpath, d) not in nested
        ]
        for name in files:
            if name.endswith(".rs"):
                try:
                    with open(os.path.join(dirpath, name), errors="replace") as fh:
                        total += sum(1 for _ in fh)
                except OSError:
                    pass
    return total


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--json", action="store_true")
    ap.add_argument("--top", type=int, default=20)
    ap.add_argument("--max-mean", type=float, help="fail if the weighted mean rebuild share exceeds this percent")
    args = ap.parse_args()

    meta = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--format-version", "1", "--no-deps", "--offline"],
        stderr=subprocess.DEVNULL))
    pkgs = {p["name"]: p for p in meta["packages"]}
    roots = {n: os.path.dirname(p["manifest_path"]) for n, p in pkgs.items()}
    all_roots = set(roots.values())
    loc = {n: own_loc(roots[n], all_roots - {roots[n]}) for n in pkgs}
    deps = {
        n: {d["name"] for d in p["dependencies"] if d["name"] in pkgs and d.get("kind") in (None, "build")}
        for n, p in pkgs.items()
    }

    memo = {}

    def closure(n):
        if n not in memo:
            memo[n] = set()
            acc = set()
            for d in deps[n]:
                acc |= {d} | closure(d)
            memo[n] = acc
        return memo[n]

    rdeps = collections.defaultdict(set)
    for n in pkgs:
        for d in closure(n):
            rdeps[d].add(n)

    total = sum(loc.values()) or 1
    rows = []
    for n in pkgs:
        rebuilt = loc[n] + sum(loc[r] for r in rdeps[n])
        rows.append({"crate": n, "loc": loc[n], "deps": len(closure(n)), "rdeps": len(rdeps[n]),
                     "rebuild_loc": rebuilt, "rebuild_pct": round(100 * rebuilt / total, 1)})
    mean = sum(r["loc"] * r["rebuild_pct"] for r in rows) / total
    top3 = sum(sorted(loc.values(), reverse=True)[:3])
    summary = {"crates": len(pkgs), "loc": total, "weighted_mean_rebuild_pct": round(mean, 1),
               "top3_loc_pct": round(100 * top3 / total, 1)}

    if args.json:
        json.dump({"summary": summary, "crates": sorted(rows, key=lambda r: -r["loc"])}, sys.stdout, indent=1)
        print()
    else:
        print(json.dumps(summary))
        print(f"{'crate':36} {'LOC':>8} {'deps':>5} {'rdeps':>5} {'rebuild%':>8}")
        for r in sorted(rows, key=lambda r: -r["loc"])[: args.top]:
            print(f"{r['crate']:36} {r['loc']:8d} {r['deps']:5d} {r['rdeps']:5d} {r['rebuild_pct']:8.1f}")
    if args.max_mean is not None and mean > args.max_mean:
        print(f"error: weighted mean rebuild share {mean:.1f}% exceeds {args.max_mean}%", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
