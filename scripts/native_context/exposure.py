"""Finite replay labels, timing checks and explicit byte-accounting scenarios."""

from collections import Counter
from statistics import median

from runner import require

PROVIDERS = {"claude", "openai", "copilot", "antigravity", "gemini", "cursor",
             "bedrock", "openrouter", "unknown"}
ROUTES = {"openai_responses", "plain_text", "append_only_text", ""}
NAVIGATION = {"plaintext_probe", "provider_native", "worker_or_child"}
GATES = NAVIGATION | {"off", "migration", "profile", "unknown_or_owned_route", ""}
TOOLS = {"bash", "bg", "agentgrep", "exec", "codemode", "batch", "read_result", "read"}


def labels(row):
    provider, route, gate = (row[k] for k in ("runtime_provider", "route", "fold_gate"))
    require(provider in PROVIDERS and route in ROUTES and gate in GATES, "unrecognized route label")
    reader, navigation = row["profile_reader"], row["profile_navigation"]
    require(type(reader) is bool and type(navigation) is bool and (reader or not navigation),
            "invalid profile flags")
    access = "navigation" if navigation else "reader" if reader else "none"
    return provider, route or "unavailable", access, gate or "unavailable"


def distribution(values):
    if not values:
        return {"n": 0}
    ordered = sorted(values)
    return dict(n=len(values), p50=median(ordered), p95=ordered[(95 * len(values) - 1) // 100],
                minimum=ordered[0], maximum=ordered[-1])


def timing(samples, row):
    for key, count, total in (("dispatch_samples_ns", "tool_offers", "write_ns"),
                              ("digest_samples_ns", "digests", "digest_write_ns")):
        values = row[key]
        require(type(values) is list and all(type(v) is int and v >= 0 for v in values)
                and len(values) == row[count] and sum(values) == row[total], "invalid operation durations")
        samples[key].extend(values)
    for field in ("load_ns", "elapsed_ns"):
        samples[field].append(row[field])


def by_tool(totals, row):
    for key in ("outputs_by_name", "tool_eligible_by_name", "digests_by_name",
                "eligible_raw_bytes", "eligible_projected_bytes", "inferred_by_name"):
        values = row[key]
        require(isinstance(values, dict) and values.keys() <= TOOLS
                and all(type(v) is int and v >= 0 for v in values.values()), "invalid tool counters")
        totals.setdefault(key, Counter()).update(values)


def calibrate(wire):
    sizes = {k: {role: body["context_schema_bytes"] for role, body in arm["measurements"].items()}
             for k, arm in wire["arms"].items()}
    require(all(size == 0 for k in ("A", "A0") for size in sizes[k].values())
            and sizes["B"] == sizes["C"]
            and sizes["D"]["worker"] == sizes["C"]["worker"] > 0
            and sizes["D"]["root"] > sizes["C"]["root"] > 0, "unexpected wire calibration")
    return sizes


def scenario(arm, role, gate, row, sizes):
    # An applied fold is a projection, while asking for a fold takes an
    # additional model request. Archived calls exclude these synthetic calls.
    calls = row["requests"]
    added = row["forced_calls"]
    cost = row["forced_request_bytes"]
    require(not added or (arm == "D" and gate == "plaintext_probe"), "invalid forced-call route")
    require(bool(added) == bool(cost) == bool(row["forced_request_tokens"]), "missing fold request cost")
    schema = 0
    if gate in NAVIGATION and calls:
        # On a native-summary route D only advertises the lookup surface.
        variant = "C" if arm == "D" and gate != "plaintext_probe" else arm
        schema = sizes[variant]["worker" if role == "worker" else "root"]
    return dict(
        schema_first_bytes=schema,
        schema_all_bytes=schema * (calls + added),
        estimated_requests=calls + added,
        estimated_history_with_fold_calls=row["history_tokens"] + row["forced_request_tokens"],
        cold_estimated_bytes=row["history_bytes"] + cost + schema * (calls + added),
        warm_delta_estimated_bytes=row["warm_delta_bytes"] + schema,
        warm_plus_cold_fold_bytes=row["warm_delta_bytes"] + schema + cost + schema * added,
    )
