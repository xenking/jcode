#!/usr/bin/env python3
"""Check lightweight crate and module dependency boundaries.

Type crates should remain data-contract crates. This guard intentionally starts
small: it blocks direct dependencies from any `jcode-*-types` crate to root or
runtime-heavy internal crates. It allows external dependencies for now, while
making internal domain leaks visible and easy to extend.
"""

from __future__ import annotations

import json
import subprocess
import sys
from pathlib import Path

from crate_partition_report import module_edges, packages

ROOT = Path(__file__).resolve().parents[1]

# Internal crates that are allowed as dependencies of type crates.
# Keep this list narrow. Add a crate only if it is itself a data-contract crate.
ALLOWED_INTERNAL_TYPE_DEPS = {
    "jcode-message-types",
}

# Internal crates that type crates must not depend on directly. Most are runtime,
# provider, UI, storage, or root behavior crates. `jcode-core` is intentionally
# blocked so it does not become the backdoor catch-all dependency for DTO crates.
FORBIDDEN_INTERNAL_DEPS = {
    "jcode",
    "jcode-agent-runtime",
    "jcode-azure-auth",
    "jcode-core",
    "jcode-embedding",
    "jcode-mobile-core",
    "jcode-mobile-sim",
    "jcode-notify-email",
    "jcode-pdf",
    "jcode-plan",
    "jcode-provider-core",
    "jcode-provider-gemini",
    "jcode-provider-metadata",
    "jcode-provider-openrouter",
    "jcode-protocol",
    "jcode-terminal-launch",
    "jcode-tui-core",
    "jcode-tui-markdown",
    "jcode-tui-mermaid",
    "jcode-tui-render",
    "jcode-tui-workspace",
}

FORBIDDEN_RUNTIME_EDGES = {
    ("jcode-base", "jcode-harness-api-server"),
}

FORBIDDEN_MODULE_EDGES = {
    "jcode-app-core": {
        ("ambient_runner", "server"),
        ("session_launch", "server"),
        ("tool", "session_http"),
    },
    "jcode-base": {
        ("bus", "message"),
        ("bus", "todo"),
        ("companion_client", "terminal_launch"),
        ("memory_jev", "memory"),
        ("model_pricing", "provider"),
        ("provider_catalog", "provider"),
        ("runtime_memory_log", "embedding"),
        ("runtime_memory_log", "embedding_stub"),
    },
}

FORBIDDEN_PRODUCTION_BASE_EDGES = {
    ("auth", "memory_rerank"),
    ("auth", "provider"),
    ("config", "auth"),
    ("config", "prompt"),
    ("config", "provider"),
    ("egress", "auth"),
    ("persistence_batch", "kv_cache_monitor"),
    ("persistence_batch", "provider_activity"),
    ("persistence_batch", "session_telemetry"),
    ("provider_activity", "persistence_batch"),
    ("provider_catalog", "auth"),
    ("session", "compaction"),
    ("session", "import"),
    ("session", "kv_cache_monitor"),
    ("session", "mobile_sync"),
    ("session", "todo"),
    ("skill", "memory"),
    ("subscription_api", "provider"),
    ("subscription_catalog", "auth"),
    ("usage", "provider"),
    ("usage", "routing_meters"),
}


def cargo_metadata() -> dict:
    result = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1"],
        cwd=ROOT,
        check=True,
        text=True,
        stdout=subprocess.PIPE,
    )
    return json.loads(result.stdout)


def is_type_crate(name: str) -> bool:
    return name.startswith("jcode-") and name.endswith("-types")


def main() -> int:
    metadata = cargo_metadata()
    package_by_id = {package["id"]: package for package in metadata["packages"]}
    workspace_ids = set(metadata["workspace_members"])
    workspace_names = {
        package_by_id[package_id]["name"] for package_id in workspace_ids if package_id in package_by_id
    }

    errors: list[str] = []
    warnings: list[str] = []

    for package_id in sorted(workspace_ids, key=lambda pid: package_by_id[pid]["name"]):
        package = package_by_id[package_id]
        name = package["name"]
        for dep in package.get("dependencies", []):
            dep_name = dep["name"]
            if (name, dep_name) in FORBIDDEN_RUNTIME_EDGES and dep.get("kind") != "dev":
                errors.append(f"{name} must not depend on {dep_name} at runtime")
            if not is_type_crate(name) or dep_name not in workspace_names:
                continue
            if dep_name in ALLOWED_INTERNAL_TYPE_DEPS:
                continue
            if is_type_crate(dep_name):
                continue
            if dep_name in FORBIDDEN_INTERNAL_DEPS:
                errors.append(f"{name} must not depend on runtime/internal crate {dep_name}")
            else:
                warnings.append(
                    f"{name} depends on internal non-type crate {dep_name}; review boundary policy"
                )

    module_packages = packages(FORBIDDEN_MODULE_EDGES, metadata=metadata)
    for name, forbidden in sorted(FORBIDDEN_MODULE_EDGES.items()):
        if name not in module_packages:
            errors.append(f"module boundary check cannot find {name}")
            continue
        graph = module_edges(name, module_packages[name])
        for source, target in sorted(forbidden):
            for site in sorted(graph.get((source, target), ())):
                errors.append(f"{site}: {name}::{source} must not depend on {target}")

    production = module_edges("jcode-base", module_packages["jcode-base"], production=True)
    for source, target in sorted(FORBIDDEN_PRODUCTION_BASE_EDGES):
        for site in sorted(production.get((source, target), ())):
            errors.append(f"{site}: jcode-base::{source} must not depend on {target} in production")

    for warning in warnings:
        print(f"warning: {warning}", file=sys.stderr)
    for error in errors:
        print(f"error: {error}", file=sys.stderr)

    if errors:
        print(f"dependency boundary check failed: {len(errors)} error(s)", file=sys.stderr)
        return 1

    print("dependency boundary check passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
