# Provider ownership in `jcode-base`

Arrows below point from consumer to owner. This is the target, not the current graph.

- `config` owns persisted settings and defaults. It does not consult login state,
  model routes, or the prompt. Cross-layer config tests can keep those dependencies.
- `provider_catalog` owns endpoint/profile metadata, model lists and rank policy.
  Ranking takes provider identity and candidate model IDs, not an auth snapshot
  or a synthetic runtime route. The catalog never opens credential stores or
  invalidates auth. Its configuration reads point to `config`.
- `auth` owns account IDs, active credential selections, OAuth tokens and
  labelled API keys. It reads `config` and catalog profile metadata. Endpoint
  transport adapters read credentials from `auth`. Login code updates the
  process routing selection at the caller's activation boundary, not from a
  credential store mutation.
- `usage` owns quota probes, persisted usage, reset operations and remote usage
  snapshots. It reads account credentials/identity from `auth` and endpoints
  from the catalog. It reports availability changes through the owner of the
  availability state, not through the provider runtime.
- `provider` owns execution and route selection. It consumes `config`, `auth`,
  and `provider_catalog`. It reads account quota from `usage` for selection and
  asks it to probe or reset when needed. `usage` never calls provider execution.
  Both consume `routing_availability` for scoped cooldowns and expiry.

The 157 baseline sites fall into these seams:

| Baseline edge | Sites | Values or effects crossing it |
| --- | ---: | --- |
| `config → auth` | 23 | Tests only: trust rules, saved-account selection, OAuth override settings. |
| `auth → provider` | 71 | Transport constants/client, route IDs and rank lists, credential detection, post-login activation, pricing invalidation and test fixtures. |
| `provider → usage` | 49 | Account availability/probes, reset windows and banked resets, startup hydration, extra usage, presentation and fixtures. |
| `provider_catalog → auth` | 14 | Account store lock, mutation invalidation, Muse credentials, model rank and fixtures. |

Credential invalidation still clears auth snapshots and auth-derived state before
returning. Merely changing a bound account does not invalidate route catalogs.
A successful usage probe clears only the matching quota unavailability. Preserve
these distinctions when moving the state or adding synchronous notification.

## Remaining production cycles

`auth`, `usage`, `provider_activity`, and `routing_availability` still form a
cycle. A Claude credential save must clear the rejected account's in-memory
and on-disk 401 state before returning. It must retain any longer 429 deadline.
Moving that call to a UI event would miss refreshes and other processes.
The account pool also ranks from quota snapshots without fetching new usage.

`session`, `recent_session_index`, `todo`, and `provider` form the other cycle.
The index is a synchronous projection of durable saves, todo titles, and
provider cache expiry. The backfill fingerprints the snapshot and journal
under a SQLite write transaction. Replacing these writes with asynchronous
notifications would change immediate resume and session-list results. A further
cut needs a dedicated index row contract and a separate cache-retention owner.

## Upstream merge points

- `auth/lifecycle/lifecycle.rs` and the old `lifecycle_activation.rs` split
  between catalog ranking and `provider/activation.rs`. Keep upstream ranking
  changes in `provider_catalog/model_ranking.rs`, not in credential storage.
- `provider_catalog/api_key_accounts.rs` and `profile_credentials.rs` moved to
  `auth/accounts/`. Keep credential writes, invalidation, and labelled lookup
  with the account store. Keep endpoint and model metadata in the catalog.
- The old `provider/antigravity.rs` split between credential probes and
  `provider_catalog/antigravity.rs`. `provider/cursor.rs` moved to
  `provider_catalog/cursor.rs` for model metadata. Upstream also moves some
  Antigravity and Cursor logic into runtime crates. Retarget edits by owner.
- Provider cooldown changes formerly landed in
  `provider/models/model_catalog_state.rs`. Account cooldowns now live in
  `routing_availability.rs`. Model availability stays with the model catalog.
- Leave `usage/disk_cache.rs` and OAuth refresh paths in place. Recent upstream
  changes to cross-process recovery and rejected-token polling touch both.
  Moving the whole cache for one edge would make those changes harder to merge.
