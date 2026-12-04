# Crate decoupling options

The gateway bridge cut drops the workspace's LOC-weighted mean rebuild share from 46.1% to 44.7%. A top-level split of `jcode-base` and `jcode-app-core` alone does not get to 35% in the current model.

## Candidate partitions

Unlisted modules stay in the original crate. Each piece lists **rebuild share / moved files / changed path sites (files containing them)**. The counts can overlap across pieces. A cycle row prices coalescing its mutually dependent pieces, not a buildable split.

| ID | Crate and new pieces | Pieces and cost | Mean | Blocking direction(s) |
| --- | --- | --- | ---: | --- |
| B1 | `jcode-base`: `gateway` | gateway **52.6% / 6 / 42 (9)**; remainder **77.0%** | 44.67% | None with direct imports. Keeping the base re-export makes a cycle: `gateway → base::logging` and `base → gateway` via the re-export, for 44.72%. |
| B2 | `jcode-base`: session and memory | session **77.0% / 62 / 1,845 (421)**; memory **77.0% / 26 / 452 (76)**; remainder **77.0%** | 44.72% | `desktop_state → storage` (334 session→base sites), `embedding → storage` (258 memory→base), `compaction → session` (107 base→session), `compaction → embedding` (26 base→memory). `memory → session` joins the cycle. |
| B3 | `jcode-base`: provider control and implementations | providers **77.0% / 167 / 4,670 (562)**; remainder **77.0%** | 44.72% | `claude_live → storage` (1,399 providers→base sites); `bus → catalog_generation` and `compaction → provider` (277 base→providers). |
| A1 | `jcode-app-core`: update and endpoints | update **52.4% / 19 / 213 (61)**; endpoints **52.1% / 2 / 50 (11)**; remainder **52.1%** | 44.62% | None with direct imports. `rollout_journal` stays behind because it calls `turn_activity`. |
| A2 | `jcode-app-core`: daemon, agent and tools | daemon **52.5% / 303 / 4,859 (338)**; agent **52.5% / 105 / 1,815 (191)**; tools **52.5% / 181 / 2,021 (279)**; remainder **52.5%** | 44.72% | `server → agent/tool`, `agent → tool`, `cache_keepalive → turn_activity`, `tool → turn_activity`, and `tool` tests → `agent`. `ambient_runner` uses all three pieces. They depend back on the remainder through `durable_state`, `build`, and `ambient`. |
| A3 | `jcode-app-core`: same runtime families together | runtime **52.5% / 590 / 7,414 (562)**; remainder **52.5%** | 44.72% | `ambient_runner → agent/ambient_tools/tool` (33 remainder→runtime sites); `agent → build` and `await_members_state → durable_state` (309 runtime→remainder). |

## What to do next

| Sequence | Model | Decision |
| --- | ---: | --- |
| A1, then B1 | 44.62%, then 44.58% | Both are acyclic in the direct-import model. Pilot A1 only if smaller update/endpoint build units are useful on their own. B1 saves less and requires retiring a re-export. |
| Invert the B3 and A2 cycles, then split | 42.29% | Optimistic DAG after removing one B3 direction and six A2 directions. That is 419 explicit path sites to disentangle, before any replacement dependency. Do not fund it on a promise of 35%. |
| One piece per top-level module in both crates | 42.44% | The model must coalesce a 170,426-LOC base component and a 252,719-LOC app-core component. Cutting only between top-level modules while preserving these edges is insufficient. |

**Recommendation:** Defer the large moves. For a 35% target, first prototype narrower interfaces inside the two large components. Put turn activity and cancellation contracts below agent and daemon, then separate the tool contract from its implementation. On the base side, isolate catalog publication from provider selection and move storage-facing contracts below the provider runtime. Rerun the model after each inversion. Also price a split *inside* `jcode-tui::tui`, since the top-level modules in these two crates do not offer a verified path below 35%.

**Owner decision:** Stop after the gateway cut, pilot A1 for smaller update builds, or authorize a below-module prototype for the 35% target?

## Reproduce

Run `python3 scripts/crate_partition_report.py` with the arguments in each line. Add `--json` for cycle edges with file and line references, `--keep-facades` to keep the compatibility re-exports, or `--cut FROM:TO` to price a proposed inversion.

```text
B1 --split jcode-base base-gateway=gateway
B2 --split jcode-base base-session=session,session_list_cache,session_metrics,session_telemetry,session_title,recent_session_index,desktop_state
   --split jcode-base base-memory=memory,memory_agent,memory_graph,memory_jev,memory_judge_metrics,memory_log,memory_rerank,memory_types,jev,embedding,embedding_stub,embedding_backend
B3 --split jcode-base base-providers=provider,provider_catalog,provider_activity,external_auth,auth,account_login,subscription_api,subscription_catalog,subscription_notice,detected_emails,claude_live,copilot_usage,routing_accounts,routing_meters,routing_service,routing_state,routing_view,catalog_generation
A1 --split jcode-app-core app-update=update,build,reload_target,reload_trace,setup_hints,startup_profile
   --split jcode-app-core app-endpoints=server_endpoint,ssh_remote
A2 --split jcode-app-core app-daemon=server,server_client,server_spawn,attachment,await_members_state,recovery_gate,session_launch,session_rebuild,restart_snapshot,turn_activity,turn_cancel_registry,wait_registry
   --split jcode-app-core app-agent=agent,advisor,cache_keepalive,incoming_message,session_effort,session_window,provider_identity
   --split jcode-app-core app-tools=tool,running_tool_registry,ambient_tools,channel
A3 --split jcode-app-core app-serve=agent,advisor,attachment,await_members_state,cache_keepalive,incoming_message,provider_identity,recovery_gate,restart_snapshot,running_tool_registry,server,server_client,server_spawn,session_effort,session_launch,session_rebuild,session_window,stream_batching,tool,turn_activity,turn_cancel_registry,wait_registry,ambient_tools,channel
```

Combine the B3 and A2 arguments with `--cut jcode-base:base-providers --cut jcode-app-core:app-agent --cut jcode-app-core:app-daemon --cut jcode-app-core:app-tools --cut app-agent:app-daemon --cut app-tools:app-agent --cut app-tools:app-daemon` for the inversion scenario. Use `--singletons jcode-base --singletons jcode-app-core` for the last row.

The model routes explicit `use` trees and qualified paths to the new crates, replacing wildcard facade exports with direct imports. It does not resolve Rust names, expand macros, preserve external re-export compatibility, or evaluate `cfg`, features, and test targets separately. Some apparent cycles may be test-only; unseen references may require more edits. LOC weights all lines equally. They do not model edit frequency, compiler parallelism, cache hits, linking, peak memory or time on the critical path.
