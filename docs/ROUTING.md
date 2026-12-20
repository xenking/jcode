# Account routing

The one design document for how Jcode chooses which login (account) serves a
session, when it leaves it, and what it says about it. It is derived from the
code and replaces the earlier usage-limit, routing-policy and API-key-account
notes.

Code owners: `crates/jcode-routing-policy` (pure engine and config types),
`crates/jcode-routing-meters` (meters to readings), `crates/jcode-base/src/routing_service`
(the daemon's service), `crates/jcode-base/src/routing_view.rs` and
`routing_meters.rs`, `crates/jcode-app-core/src/server/execution/routing`
(the turn path), `src/cli/routing.rs` (`jcode routing`),
`crates/jcode-session-types/src/routing_acct.rs` (`/acct`),
`crates/jcode-config-types/src/runtime/provider.rs` (`[provider]` failover keys).

Other routing docs: [ACCOUNT_ROUTING.md](ACCOUNT_ROUTING.md) is the original
account-pool and plan-priority note (kept as written; this document wins on any
conflict). [MODEL_ROUTING.md](MODEL_ROUTING.md) is about which *model*
each role (workers, review, titles, compaction) uses, not which account.
[prompt-cache-keepalive.md](prompt-cache-keepalive.md) covers keepalive pings.

## 1. Two layers, and which one is on

| Layer | Switch | What it is |
| --- | --- | --- |
| Account pool (legacy) | always present | `account-pool.json`: membership, order and priority of logins. Used for session start, same-provider failover and cross-provider failover **only while the routing policy is not in charge**: with `[routing] mode = "auto"` routing is the one decider per provider, and the pool's pre-request rotation, banked-reset redemption and same-provider failover prompts stand down (the pool still supplies membership, order and priority). |
| Routing policy | `[routing] mode` | The routing accounts are the Auto-switch list of the accounts page (section 2, "The Auto-switch list"), in that order; `[[routing.accounts]]` only overrides one account's kind, priority, limits, egress, models or icon. `[[routing.budgets]]` adds budgets. A pure engine decides per turn; a daemon service applies it. |

`[routing] mode` (default **`off`**):

- `off`: the policy is ignored and costs nothing. The account pool behaves as before.
- `shadow`: every decision is computed and logged (decisions log, daemon log) but nothing is applied. The pool still rotates accounts.
- `auto`: decisions are applied. For a provider that has a saved login serving the session's model the policy owns account choice and the pool rotation stays out of the way. A provider with no saved login stays on the pool.

Routing is **inactive for a turn** (the pool behaviour applies) when the mode is
`off`, when `[routing]` fails validation (a warning is logged; `jcode routing
status` lists every problem), or when the session's provider has no routing
account that serves its model. Routing never blocks a provider it does not
describe.

Automatic routing only chooses **between accounts of one provider for the same
model** (`anthropic` and `claude` are the same family). A routing gate can
offer an explicit switch to another model or provider. Legacy failover is
separate (section 7). API-key providers can hold several labelled keys (section 9).

## 2. Accounts

An account id is `provider:label` for a labelled login (`claude:claude-fox`,
`openai:openai-otter`, `opencode-go:second`) or a bare `provider` for a single
credential. An unlabelled `claude` or `openai` id is the API-key route of that
provider. Ids accept ASCII letters, digits and `- _ . @`.

### Kinds

| Kind | Meaning | Paid? |
| --- | --- | --- |
| `subscription` (default) | Rate windows (5h, 7d, model-scoped) that reset on their own. | no |
| `credits` | A prepaid or monthly grant spent in money or credits, with its own reset date. | yes |
| `metered` | Pay per token. No reset, nothing is lost when unused. | yes |

`credits` and `metered` are "paid": the automatic path uses them only when paid
routing is allowed (section 4).

### Capacity multiplier

Subscription percent windows are compared in absolute capacity units. One unit
is one API-equivalent USD. Every percent window has an effective scale in USD
per percent; its room is `percent left x effective scale`. The plan multiplier
is a ratio, not a dollar scale: Claude Max 20x is 20, Max 5x and team seats are
5, other unknown plans are 1; `[[routing.accounts]] multiplier` overrides one
account. The three scale sources rank:

1. **measured**: when `request-usage-v1.sqlite3` has complete priced history
   covering a percent window that moved at least 5 points, the account's own
   API-equivalent cost divided by percent moved is its USD-per-percent scale.
2. **derived from calibrated siblings**: per provider, calibrated accounts
   establish the base USD-per-percent for one plan multiplier unit as the
   median of `measured / plan multiplier` over those accounts. An uncalibrated
   account of that provider gets `plan multiplier x base`, so a calibrated 20x
   at $3.00 per percent gives an uncalibrated 5x sibling $0.75 per percent.
   Status names the calibrated account(s) it was derived from.
3. **plan default**: only when no account of that provider is calibrated, the
   documented $1-per-percent per 1x plan fallback applies (`plan multiplier x
   $1`).

### Priority

Lower number wins. `priority = 2` is flat. `priority = { fable = 1, default = 2 }`
is per model class: the class of the request's model is `opus`, `sonnet`,
`haiku`, `fable` or `spark` when the model id contains it, otherwise the
lowercase words of the model id joined by `-`. A class missing from the map
falls back to `default`; with no `default` the account sorts after every ranked
one. Priority is the only thing that places a paid account behind a
subscription: there is no ranking by kind, so give credits and metered accounts
a higher number than the subscriptions they back up.

### Model globs

`models = ["claude-*"]` limits an account to model ids matching a `*`-glob. An
empty list serves every model. If no account serves the requested model the
decision is a block ("no routing account serves ...").

### Priority in the legacy pool

Priority comes from `account-pool.json` (`priorities`
map keyed `provider:label`, zero-based, lower first); the routing policy reads it
too. When a key has no override
it is derived from locally stored plan metadata, never from the network:

| Account | Default priority |
| --- | --- |
| Claude `max`, `max_5x`, `max_20x`; OpenAI `pro`, `promax`, `enterprise`, `edu` | 0 (shown P1) |
| Standard and unknown plans | 1 (P2) |
| Free plans, API keys (`*-api`, key-only providers) | 2 (P3) |

Pool membership: OAuth and device logins and the Jcode subscription join by
default, API keys and `antigravity` stay manual, `excluded` beats `members`.
In `/account` select a login and press `[` (higher priority), `]` (lower) or
`Ctrl+R` (back to the plan-based default); rows are dimmed by priority, with no
numeric badge. Rotation cycles within a priority tier, starting after the current account, and
ranks a fresh healthy usage report ahead of unknown quota inside a tier.
Missing Claude plan metadata is backfilled at startup through the profile
endpoint, at most two requests at a time and at most once per account per
fifteen minutes per process. The TUI cycles saved OAuth accounts with
`Ctrl+Alt+J` / `Ctrl+Alt+K`.

### The Auto-switch list

The accounts page has two groups, **Auto-switch** (ordered) and **Manual**, and
a switch **On / Off** on the Auto-switch group. The page is the one place the
user sets the pool; the routing policy reads exactly what it shows.

| On the page | In files | Effect |
| --- | --- | --- |
| Account in the Auto-switch list, position N | `account-pool.json` `members` (order), `excluded`, `priorities` | A routing account. Its position is its priority (first is the default for new sessions, the rest take over in order when one runs out or fails), unless `[[routing.accounts]]` sets a `priority` for it |
| Account in Manual | `excluded`, or never placed and not a default member | Not routed: nothing moves a session to it. A session the user put on it stays there |
| Switch Off | `account-pool.json` `"manual": true` | Nothing moves a session by itself: routing is off whatever `[routing] mode` says, and so are the pool's rotation, same-provider and cross-provider failover and the fresh-session pool pick. A blocked account fails the request, and the error names the account |

Never-placed accounts follow `default_member`: OAuth and device logins and the
Jcode subscription are in the list, metered API keys (`opencode-go`,
`huggingface`, a local `omlx`, `cerebras`, the `*-api` routes) and `antigravity`
are in Manual until the user drags them in. Only a `[[routing.accounts]]` entry
that names a saved login adds it when the page keeps it in Manual; nothing is
copied between the two files. Removing the `manual` key (or switching On) returns
to the previous behaviour; an absent file means On.

## 3. What is measured

The engine never touches the network. Each decision reads a **snapshot** built
from caches (`routing_meters.rs`):

- Claude and OpenAI readings come from the per-account usage caches that `/usage`
  and the account pickers fill. OpenCode (Zen/Go) and Cursor readings are pushed
  by the code that fetches them and expire after 15 minutes. Spend ledger
  budgets read the local ledger (`spend-ledger-v1.sqlite3`), which only contains
  spend jcode itself priced.
- The snapshot is shared for 10 seconds. While routing is not `off`, the daemon
  refreshes the caches every 150 seconds; the first decision of a daemon's life
  waits up to 4 seconds for a first fetch.
- A **reading** is a window (`5h`, `7d`, `30m`, `2w`, `month`, `month@15`), a unit
  (`percent`, `usd`, `credits`, `tokens`), used, the provider's cap for non-percent
  units, the reset time and an optional model class (a window that only counts for
  one family). Windows whose length a label does not state are never given a guessed
  length. **An unreadable meter is never a zero and never disqualifies an
  account**; it shows as unknown.
- A **balance** is what a provider says is left in credits, with the date it
  lapses only when the provider states one. A ChatGPT login's prepaid credit
  balance is one: its response states no date, so it never gets one. A balance
  with a stated date counts as room lost at that date. A balance without one is
  spent after every pool that resets and, at equal priority, after accounts with
  plan room; when ChatGPT keeps serving from it, a spent plan window does not park
  the account. An unstated, unlimited, empty, lapsed or old balance is no pool.
  Cursor's dollar pool and Anthropic's organization grants are not read as balances yet.
- Reset grants (earned weekly or Fable resets) come from cached metadata
  only, and only unexpired, non-imported ones count.
- Request history (`request-usage-v1.sqlite3`) already records each completed
  turn's time, provider, route (`api_method`, `@label` for a routed login) and
  API-equivalent cost. The snapshot reads it for the owner's trailing 7-day
  demand rate across all accounts of the routed provider (API-equivalent USD
  per wall-clock second) and for per-account measured USD-per-percent scale.
  No new store is written.
- Per-account state learned over time (`routing-health.json`): each account's
  consecutive-failure count and eviction deadline. It survives daemon reloads.
- Egress availability (`EgressDown` when a `required` proxy is unreachable) is
  layered on top, see section 8.

## 4. How an account is chosen

`decide(policy, snapshot, intents, request, now)` is a pure function. The
request carries the model, its class, the role (`interactive`, `subagent`,
`headless`), the current account, the parent session's account and a cache
context. In order:

1. **Human intents** (section 5): `pin`, then `switch`, then `hold` (interactive
   sessions only). The named account is used if it is ready and under its
   limits. A pinned account that is unavailable (evicted, egress down) **blocks**
   the turn; an unavailable switch or hold is skipped. A chosen account that
   reached a limit with `on_limit = block` blocks; otherwise it opens a **gate**
   (a person chose it, so spending past its limit is a question, not a switch).
2. **Paid allowed?** The `paid` intent first, else `[routing] paid`
   (default `auto`). With paid off, `credits` and `metered` accounts are removed
   from the automatic candidates. Pins, switches and holds can still name them.
   Candidates are the accounts that are ready and not at a limit.
3. **Rank candidates** by, in order:
   1. *use-or-lose* accounts first: an account whose room in its longest percent
      window is at least what it can absorb before its deadline (section 6).
      Among them the earliest deadline wins, then priority. The current account
      stays use-or-lose until its room falls below 0.7 of that absorb amount
      (hysteresis, no flapping);
   2. without any use-or-lose account, the legacy non-percent losing-room order
      for credit/ledger pools behind their pace line and balances with a reset,
      soonest loss first;
   3. *priority* for the request's model class;
   4. plan room before a balance with no reset (`on_balance`), then *price* λ
      (lower first, see section 6), the *current* account, lighter *load*
      (highest percent reading, known before unknown), then *config order*.
4. **Child start**: a subagent's first turn starts on its parent's account if
   that is allowed and ready, so both share the cached prompt prefix.
5. **At the wall**: if the current account reached a limit, first try to redeem
   a reset grant that would expire unused; then its `on_limit` applies: `block`
   blocks, `ask` opens a gate, `switch` falls through to ranking.
6. **Use the best candidate.** If it is not the current account and the cache is
   warm, the session stays while its account can still serve and the better
   account becomes `pending`; it leaves a warm cache only when the account is
   hard-blocked (see "Cache seams"). At a cold seam the move is free. With no candidate left the decision is a gate (interactive
   sessions) or a **block** (subagents, headless), with the reached limits as the
   reason; if every account is `block` the decision is a block.

The reason string of a decision names the cause, for example `claude:b ranks
first`, `claude:b: 115 units would be lost at its reset in 8h`, `grant on
claude:b expires in 60h; 115 units would be lost`, `pinned to claude:a`,
`claude:a cannot serve (claude:a 5h 99%), moving to claude:b`. A forced move
always names why the old account could not serve: the window and percent, an
eviction, a down proxy or a `block` budget. Use-or-lose room drains first only
where the session has nothing to lose: at its start (a new session has no
account to leave, the reason never names one) or with a cold cache. A warm
session is never moved for use-or-lose.

### Limits (when an account counts as spent)

For each percent window the account is spent when `used >= ceiling`, where
`ceiling = limit_pct - subagent_reserve_pct` (subagents only; interactive: no
reserve). The ceiling is soft: it only steers where a session starts or goes
at a cold seam. No burn-rate history lowers it. A warm session is never moved
by it (see "Cache seams").

Non-percent readings are spent at the provider's own cap. A matching
`[[routing.budgets]]` replaces the default ceiling of a window with the same
length and unit (provider meter) or adds a ledger pool. A budget at its limit
adds a hit with its `action`; at `warn` it only adds a warning. The effective
action is the strictest of the account's `on_limit` and the budget's `action`
(`audit` records only, `switch` moves on, `ask` gates, `block` refuses). `ack`
clears `ask`/`switch` limits on an account for a while, never `block`.

### Cache seams and the option table

A session is at a **seam**: `start` (no history), `cold` (cache TTL expired,
right after a compaction or a model switch, or after a failed turn) or `warm`.
A cold seam moves for free. A warm session **stays on an account that can still
serve** and leaves only when that account is hard-blocked, or when a person pins,
switches or holds. A merely better account (higher priority, use-or-lose, past
the soft `limit_pct` ceiling) becomes `pending` and is taken at the
next start or cold seam. Hard-blocked means a percent window at 99% or more, a
provider cap reached, a `block` budget, an evicted account or a down egress
proxy.

A forced move costs a cache rewrite on the target, so it takes the cheaper of
two ways out. With `C` the cached context tokens, `S` the compacted size (a
quarter of `C` unless measured), `write`/`read` the provider's cache factors and
`λ` the prices of section 6:

| Option | Cost |
| --- | --- |
| Move | `C*write*λnew` |
| Compact, then move | `C*read*λcur + S*5*λcur + S*write*λnew` |
| Redeem a reset on the current account | free when the grant would otherwise expire unused; the cache survives |

A plain move wins a tie. Compaction is an option only when it can run: the
context is at least the manual-compaction floor (10% of the budget) and holds
more messages than the turns compaction keeps. Otherwise the forced move is a
plain move. When a planned compaction does not start the move still happens
(it was forced anyway); that is logged at info, and the move carries a warning
only if a compaction that started failed. Cache factors: Anthropic 5-minute writes 1.25x, 1-hour
writes 2x, reads 0.1x (the tier follows the session's cache TTL, 5m when at most
300 s); other providers write 1x and read at the catalog's cached-input ratio,
1x when unknown.

## 5. Intents: how a person steers

Intents live in `JCODE_HOME/routing-state.json` (atomic writes, expired entries
pruned). They may only name routed accounts (saved logins the pool does not exclude). They take
effect on the session's next turn decision, and only when routing is not `off`.

| Intent | Scope | Default span | Effect |
| --- | --- | --- | --- |
| `pin <id>` / `off` | the session and children spawned later | until cleared | always that account; blocks if it is unavailable |
| `switch <id>` / `off` | this session only | until cleared | move there; beats hold and ranking |
| `hold <id> [dur]` / `off` | all interactive sessions | 4h | prefer that account |
| `ack <id> [dur]` | the account | 30m (gate answer: up to 24h) | keep spending past `ask` limits |
| `paid auto\|off\|<dur>` | global | until changed | whether the automatic path may use paid accounts. A duration allows until then, **then the stored intent becomes `off`** (not the config value) |
| `unstick` | session + global | n/a | drops this session's switch, the hold, and every eviction (daemon only; `jcode routing unstick` drops the hold) |

Durations: `30m`, `2h`, `1h30m`, `1d`.

### Gates

A gate holds a turn at a reached limit until a person answers. Only interactive
sessions get one; subagents and headless runs block with the reason. Options
offered: `Switch` to an available route, `CompactSwitch` (compact on the warm
account first, when that is cheaper), `RedeemReset` (a grant clears the reached
windows), `Wait` until the window resets (held at most 12 h), `Ack` on
the current account (unless it is `block`), and cancel. A gate nobody answers
fails the turn after 30 minutes; a client that disconnects fails it at once. A
turn re-decides at most four times after gate answers. A switch option names
the exact model and provider and labels paid spend. The gate offers one route
per routed account, preferring the current model where supported. It checks the
model catalog, account and budget scope, and estimated prompt fit again on
selection. A stale choice reopens the gate if options remain.

The gate event can carry a typed `limit` and a switch option can carry a typed
`target`. Older clients can still render `reason` and `detail`. A successful
gate-answer RPC only confirms delivery. After accepting Wait, the daemon emits
an update with the same gate ID and `wait: {resets_at, recheck_at}` in Unix
seconds. The next check is up to 12 hours away and includes five seconds of
slack after a nearer reset. Repeating Wait keeps the deadline. Cancel remains
available until `routing_gate_closed`.

## 6. Capacity, use-or-lose and prices

Subscription capacity is absolute. A percent window's room in units is
`percent left x effective scale`, where the effective USD-per-percent scale is
the account's own measurement, otherwise its plan multiplier times the median
calibrated provider base, otherwise the `$1 x plan multiplier` plan default
(section 2). Status labels the source `measured`, `derived from <account>` or
`plan default`.

All of an account's percent windows take part. The longer window(s) hold the
room; the shorter (for example 5h) windows cap throughput:

- **Deadline** is the holding window's reset or the expiry of an unredeemed
  reset grant that clears it, whichever is sooner. Throwing the room away before
  a grant lapses lets the grant refill a full window instead.
- **Absorb** before the deadline is `min(forecast demand rate x time to
  deadline, throughput the shorter windows allow in that time)`. The forecast
  is the owner's own trailing 7-day API-equivalent spend across all accounts of
  the routed provider divided by 604800 seconds (nights and weekends included).
  The status view and request routing use the same provider families. For
  example, Codex and OpenAI share one forecast. A Claude account with no
  priced history keeps an unknown forecast even when OpenAI has recent spend.
  Throughput is each shorter window's current room plus full window capacity
  for each reset inside the deadline; without a shorter window the forecast
  term alone bounds absorb.
- An account is **use-or-lose** when its holding room is at least absorb. The
  current account uses the same test with `0.7 x absorb` as its threshold, so
  spending it does not immediately hand the session back. With no history
  (`forecast = None`) no account is use-or-lose and priority decides.
- Use-or-lose accounts beat priority; among them the earliest deadline wins,
  then priority. The remaining tie-breaks are unchanged (§4).

### Prices (λ)

λ is what one unit of an account's quota is worth now:

- an expiring pool: scarcity = the steady pace to the reset (`capacity *
  left_share`) / room left. Unknown reset: the used share. No room: infinite.
  Multiple pools: the largest;
- `credits`/`metered` with no pool reading: the account `weight`;
- an unmeasured subscription: 1.

### Economics rules 1-7

The code and its tests refer to these by number (`economics_tests.rs`,
`scripts/mutate_routing_economics.py` mutation-checks one assertion per rule).

1. A cold seam moves for free: session start, an expired cache TTL, right after a
   compaction, after a model switch, after a failed turn.
2. A warm session moves only when its account is hard-blocked, or when a person
   pins or switches.
3. A short throttle retries on the same account (section 7, item 2). Exhausted
   quota or a broken credential evicts the account and moves at once.
4. At the wall, in order: redeem a reset that would expire unused (the cache
   survives); a later-usable grant is offered at the gate next to `ack`, a switch,
   compact-then-switch and wait. Interactive sessions see the gate; subagents and
   headless runs block.
5. Reset grants are never wasted: the sweep redeems one ten minutes before expiry
   if that restores used quota, and until then its expiry shortens the holding
   window's deadline so use-or-lose room drains there first.
6. Keepalive pings follow the ping-versus-rebuild rule in the Keepalive subsection.
7. Children start on their parent's account when it can serve them. A resumed
   session starts on the account that last served it (an OAuth login through the
   session route, a labelled API key through `routed_key_account`).

### Reset grants

A grant lists the windows it clears and its expiry. Rules:

1. at the wall, a grant that would expire unused is redeemed and the session
   stays (the cache survives); otherwise it is offered at a gate;
2. every ~150 s, in `auto`, grants due within **10 minutes** are redeemed if
   that restores used quota on a window they clear (the sweep);
3. a grant is claimed once per daemon, whatever the outcome, using the provider's
   own claim code and its cross-agent lock. Nothing here buys credits.

### Keepalive

Prompt-cache pings run only while a session waits on swarm workers. A ping costs
`C * read * λcur`; pinging continues while the pings expected until the wait ends
cost less than a rebuild. See
[prompt-cache-keepalive.md](prompt-cache-keepalive.md).

## 7. Failover

Several mechanisms exist; the first that applies owns a failed turn.

1. **Routing policy** (`mode = auto`, provider covered): on a limit or
   credential error the failure is fed to the health tracker and the turn is
   decided again as a cold seam, up to **3 distinct re-decisions per turn**.
   - A *definitive exhaustion* (usage/credit messages such as `usage limit
     reached`, `insufficient_quota`) or an exhausted account limit evicts the
     account at once; anything else counts toward `evict_after` consecutive
     failures (default 3). An eviction lasts `evict_for` (default `30m`; 30 min
     if `[routing]` is invalid). A success clears the streak but never shortens an
     eviction. `unstick` clears evictions.
   - If no other account can serve, the turn fails with the original error plus
     `routing has no other account to move to` (or the block reason). Routing
     does **not** automatically fall through to another provider. An attached
     interactive client can explicitly choose an eligible route at a gate.
   - The provider is told to hand a limit to routing at once (fail fast) only
     while another account can serve; otherwise it keeps its own same-account
     retries.
2. **Provider recovery on the same account**: bounded retries. On Anthropic an
   ambiguous 429 / rate-limit retries on the current account (at most the usual
   three total attempts) when there is no `Retry-After` or it is at most 5
   seconds, if `anthropic_retry_recoverable_rate_limits` is on. Explicit
   exhaustion, auth failures and long delays go to account routing at once.
3. **Same-provider account failover** (the pool; `same_provider_account_failover`,
   default `true`): when routing is not in charge, another pool member of the same
   provider is tried, cycling within a priority tier. Metered API keys are not pool
   members by default, so nobody is billed silently.
4. **Cross-provider failover** (`cross_provider_failover`): the same prompt is
   resent on another provider's pool-approved route.
   - Modes: `countdown` or `manual` (aliases `off`, `false`, `disabled`, `none`
     mean manual; `auto`, `automatic` mean countdown). **The default in code is
     `countdown`**: the TUI shows `Switching to X in 3s. Esc to cancel.` and
     resends; `manual` only shows a notice. The owner confirmed this design; do
     not change the default without a new decision.
   - `exhausted_usage_immediate_failover` (default `true`): a *definitive*
     exhaustion skips the countdown; ambiguous failures keep it. `manual` always wins.
   - Desktop and SDK clients that opt in (`supports_server_failover`) get the
     switch performed by the server, with the same pool rules (at most 3
     switches, source and target must be pool members, `countdown` mode
     required). Server-run turns (spawned workers, wake, reload resume) always
     apply it. The fallback serves only the failed turn. The next turn uses
     the selected model, and the transcript records both transitions.
   - While routing owns the session's provider the client never runs its own
     rotation; the user only gets the manual suggestion.
   - Nothing enrolls accounts, enables API billing, buys credits or bypasses the pool.
     If no approved route remains Jcode reports the failure.
5. **Excluded models**: `failover_excluded_models` (default `["opus"]`): case-
   insensitive substrings of the model id, `*` wildcard, matched against the model
   (never the provider name). Applies to automatic model, account, provider and
   worker failover. Explicit `/model` or `spawn model=...` still work; if nothing
   eligible remains the original turn fails. `[]` disables the exclusion.
   An auth failure may rotate credentials but never silently picks a different model.
6. **Worker model fallbacks** (`[agents] swarm_model_fallbacks`) run after the
   account router, respect the worker allowlist, and serve only the failed
   turn. See [MODEL_ROUTING.md](MODEL_ROUTING.md). Transient transport failures
   retry the current model first when they can be replayed safely. A failure
   after an uncheckpointed native tool result is surfaced instead of replayed.

Earned resets are separate from routing: `openai_auto_banked_reset` (default
`true`), `anthropic_auto_fable_reset` (`false`), `auto_reset_only_when_no_routes`
(`true`), `auto_reset_trigger` (`blocked_wait_over`), `auto_reset_min_wait_minutes`
(10).

## 8. Egress

`[egress.<name>] url = "http://..."` (also `https://`, `socks5://`, `socks5h://`),
`required = true` (default). `[[routing.accounts]] egress = "<name>"` sends every
request of that credential (inference, token refresh, usage meters) through the
proxy, whatever the routing mode. A bare provider entry (`claude`) applies to its
logins; the exact id wins. Routing snapshots briefly cache proxy probes.
If the current turn's required proxy is unreachable, the turn waits for that
proxy and automatically continues on the same model when it answers. This
does not count as a provider retry or an account failure. Desktop shows the
reason and offers **Retry now**, which probes immediately. Required egress
never sends directly. With `required = false`, requests go direct with a
warning if the proxy is unavailable.
## 9. API-key accounts

API-key providers hold several labelled keys the way Claude and OpenAI logins
hold several accounts: two OpenCode Go subscriptions, Hugging Face keys billed
to different organizations, several keys on one named OpenAI-compatible
provider. The ids are the routing account ids of section 2: `opencode-go` is the
unlabelled key (existing setups keep working), `opencode-go:second` a labelled
one. Providers are the built-in OpenAI-compatible profiles (`opencode`,
`opencode-go`, `huggingface`, `deepseek` and the rest of the login catalog) and
`[providers.<name>]` entries of type `openai-compatible` or `openrouter`. The
generic `openai-compatible` profile and the Muse subscription take no labels.

```sh
jcode login opencode-go --account second                  # paste or pipe the key
jcode auth keys add gateway team --api-key-env TEAM_KEY   # named provider
jcode auth keys list [PROVIDER] [--json]                  # * marks the key requests use
jcode auth keys use opencode-go second                    # from the next call on
jcode auth keys use opencode-go                           # back to the unlabelled key
jcode auth keys remove opencode-go second
```

In the TUI: `/account <provider> switch <label>`, `/account <provider> remove
<label>`, `/account list`. Keys are stored in `api-key-accounts.json` next to the
other credential files (mode 0600) and are never printed. The first labelled key
of a provider with no unlabelled key becomes active on its own; a labelled key
never replaces the unlabelled one.

**In routing and usage.** A saved key takes part in routing like any saved
login, as a `metered` account unless `[[routing.accounts]]` sets `kind`
(`subscription` for a plan such as OpenCode Go). `/usage` shows every key as its own entry with its own
windows, for example `OpenCode Go (API key) [second]`. OpenCode and Cursor windows
reach routing as pushed readings (section 3). Metered spend is recorded in the
local ledger under the exact account id of the key in use (`opencode-go:second`
for a labelled key, the original `openai-compatible:opencode-go` entry for the
unlabelled one), and ledger budgets (section 4) count it.

**`key_command`** for a Keychain or password manager: an argv array with no
shell, whose trimmed stdout is the key. Cached in memory until the config
reloads, never written to disk or the log. A command that fails, times out or
prints nothing gives an error naming the account and program; Jcode never falls
back to another key. Values beginning with `!` are plain text and never executed.

```toml
[providers.gateway]
base_url = "https://gateway.example/v1"
key_command = ["security", "find-generic-password", "-s", "gateway", "-w"]
key_command_timeout_secs = 15        # default 15, clamped to 1..=120

[api_key_profiles.opencode-go.keys.vault]
key_command = ["op", "read", "op://Private/opencode/credential"]
```

**Headers and base URL.** `[api_key_profiles.<id>] headers` (and
`[providers.<name>] headers`, which also applies to OpenAI-compatible requests)
are sent with every request; `[api_key_profiles.<id>.keys.<label>] headers`
overrides them per key (`X-HF-Bill-To` for per-organization billing). An invalid
header name or value stops the request with an error naming the header, not its
value. `[api_key_profiles.<id>] base_url` points a built-in profile at a proxy.

**Price overrides.** `[api_key_profiles.<id>.costs."<model or * glob>"]` and
`[providers.<name>.costs."*"]` take `input`, `output`, `cache_read`, `cache_write`
(USD per 1M tokens); the most specific match wins and omitted categories use the
catalog price. They drive the cost shown in the TUI and the spend ledger.

## 10. What is logged where

| Where | What | When |
| --- | --- | --- |
| Chat transcript | One row `Provider: old -> new (cause)` (role `setting_change`), plus Model, Reasoning effort, Mode rows, from `setting_log` | Only when the session's provider/account/model actually changes; the request-boundary net re-checks every turn and writes nothing if nothing changed. The routing table is not a transcript item (see "Icons, popover, account-aware picker") |
| Wire events | `RoutingDecision {account, reason, warnings, pending}` (drives the account chip), `RoutingGate`/`RoutingGateClosed`, `RoutingStatus {text}`, `RoutingView` | every decided turn / gate / on request |
| Decisions log | `JCODE_HOME/routing-decisions.jsonl` (rotated to `.1` at 8 MiB): `at, time, mode, session, model, role, seam, current, decision, account, reason, warnings, pending, applied` | one line per decision in `shadow` and `auto`; `decision` is `stay`, `move`, `pending`, `compact`, `redeem`, `gate` or `block`; `applied` is true only for an applied `move` |
| Daemon log | `routing[auto\|shadow]: session=.. model=.. current=.. <decision> <account> (<reason>)`; `routing: ...` warnings for invalid config, failed binds, failed or unconfirmed reset claims | same moments |
| `routing-state.json` | intents | on change |
| `routing-health.json` | failure counts, evictions | throttled (30 s) or at once on a failure |
| `spend-ledger-v1.sqlite3` | one row per billed API-key call | per call |

The routing table (`status` text) is for **on-demand inspection only** and is not
written into the chat.

## 11. Configuration reference

Everything below is read from `config.toml`; defaults are from the `Default`
impls (`crates/jcode-routing-policy/src/config.rs`,
`crates/jcode-config-types/src/runtime/provider.rs`). An invalid `[routing]`
disables routing for the turn and is reported, it never breaks loading the rest
of the config. Retired keys still load and are ignored; one warning (also in
`jcode routing status`) names every one the config sets.

### `[routing]`

| Key | Default | Meaning / validation |
| --- | --- | --- |
| `mode` | `"off"` | `off`, `shadow`, `auto` |
| `paid` | `"auto"` | `auto`, `off`: may the automatic path use credits/metered accounts |
| `limit_pct` | `95` | percent at which a window counts as spent (ceiling). > 0 and <= 100 |
| `subagent_reserve_pct` | `5` | subagents leave an account this many points earlier. 0..100 |
| `evict_after` | `3` | consecutive failures that evict an account. >= 1 |
| `evict_for` | `"30m"` | eviction length (`30m`, `5h`, `7d`, `2w`) |
| `accounts`, `budgets` | empty | see below |

Retired and ignored (a config that sets them still loads): `reserve_floor_pct`,
`reserve_horizon_min`, `hysteresis_pct`, `move_margin_pct`, `horizon_turns`.

### `[[routing.accounts]]`

Optional. Every account on the Auto-switch list is routed without an entry; an
entry only overrides the keys it sets for the account with that `id`, and naming a
saved login adds it even when the page keeps it in Manual. An entry for an id that
is not a saved login is kept as written.

| Key | Default | Meaning / validation |
| --- | --- | --- |
| `id` | required | `provider:label` or `provider`; unique |
| `icon` | unset | emoji shown first wherever the account is named, even when it is the provider's only account. Unset: the default (the animal of the label, else a stable hash pick, `jcode_session_types::account_icon`) is shown only when the provider has more than one account |
| `kind` | the saved plan's (subscription for OAuth plans, metered for API keys) | `subscription`, `credits`, `metered` |
| `priority` | the pool's priority | integer, or a map by model class with optional `default`; empty map is an error |
| `models` | `[]` (all) | `*`-globs of model ids this account serves |
| `egress` | unset | name of an `[egress.*]` entry that must exist |
| `on_limit` | `"switch"` | `switch`, `ask`, `block` |
| `weight` | `1.0` | multiplies the price of credits/metered accounts. > 0 |
| `multiplier` | the saved plan's (Max 20x 20, Max 5x / team 5, else 1) | plan multiplier ratio for percent windows (effective USD/percent is derived per Capacity multiplier, section 2), > 0 |
| `drain_before_reset_h`, `drain_limit_pct`, `pacing`, `pacing_slack_pct` | retired | ignored: absolute capacity and use-or-lose choose the account |

### `[[routing.budgets]]`

Exactly one of `account` (must be a routed account), `provider`, `model` (glob) sets
the scope. `name` unique and required. `meter` `provider` (default) or `ledger`;
`window` (required) one of `30m`, `5h`, `7d`, `2w`, `calendar-month`, `month@15`
(day 1..=28); `unit` `percent` (default), `usd`, `credits`, `tokens`; `warn`
(unset); `limit` (required, > 0, percent <= 100); `action` `ask` (default),
`audit`, `switch`, `block`. A ledger budget counts `usd` or `tokens` only;
`warn` must be positive and at most `limit`.

### `[egress.<name>]`

`url` (`http://`, `https://`, `socks5://`, `socks5h://`), `required` (default `true`).

### `[provider]` failover keys

| Key | Default |
| --- | --- |
| `cross_provider_failover` | `"countdown"` (3 s cancelable countdown); env `JCODE_CROSS_PROVIDER_FAILOVER` |
| `exhausted_usage_immediate_failover` | `true` |
| `same_provider_account_failover` | `true`; env `JCODE_SAME_PROVIDER_ACCOUNT_FAILOVER` |
| `anthropic_retry_recoverable_rate_limits` | `true` |
| `failover_excluded_models` | `["opus"]` |
| `openai_auto_banked_reset` | `true` |
| `anthropic_auto_fable_reset` | `false` |
| `auto_reset_only_when_no_routes` | `true` |
| `auto_reset_trigger` | `"blocked_wait_over"` (or `exhausted`) |
| `auto_reset_min_wait_minutes` | `10` |

```toml
[routing]
mode = "auto"
paid = "off"

[[routing.accounts]]
id = "claude:claude-fox"
icon = "🦊"
priority = 1

[[routing.accounts]]
id = "claude:claude-panda"
kind = "credits"
priority = 9
on_limit = "ask"

[[routing.budgets]]
name = "claude-credits-month"
account = "claude:claude-panda"
meter = "ledger"
window = "calendar-month"
unit = "usd"
warn = 90
limit = 100
action = "ask"
```

## 12. Surfaces

### CLI

- `jcode routing status [--json]`: mode, config problems and retired-key notes,
  paid state, hold, acks and every routed account (kind, priority, on-limit,
  models, egress), and the config notes (retired keys). This is the place to read
  the table and the notes; they are also logged once per daemon start and never
  shown in the Desktop.
- `jcode routing paid auto|off|<dur>`, `hold <id> [dur]|off`, `ack <id> [dur]`,
  `multiplier <id> <x|auto>`, `unstick`. `multiplier` persists the account's
  `[[routing.accounts]] multiplier` override (`20x` or `20`) or clears it with
  `auto`; the same server operation backs the Desktop routing panel's inline
  multiplier control.
- No `pin`/`switch`: those are per session.

### `/acct` in a session (TUI and Desktop)

`/acct [status]`, `pin <id>|off`, `switch <id>|off`, `hold <id> [dur]|off`,
`ack <id> [dur]`, `paid auto|off|<dur>`, `unstick`. The daemon validates ids and
durations against the routed accounts and answers with text
(`RoutingStatus`). Parsing and completion are shared in
`jcode-session-types/src/routing_acct.rs`.

### Exact model and account pins

Use `/acct pin-route <account> <api-method> <model> [duration]` to pin the
next turn in this session to one credential and model. With no duration the
pin stays until `/acct unpin-route`; it survives reattachment and daemon
restart. A timed pin stops applying at its expiry without changing the
session's underlying model selection. `/acct route-status` shows the effective
pin, including scope and expiry.

`/acct pin-route-server <account> <api-method> <model> <duration>` sets a separate
default for sessions on the connected server. A session pin takes precedence.
`/acct route-status server` inspects just that default, and
`/acct unpin-route-server` clears it. Changing the server default requires a
host-authorized connection, not a phone-scoped pairing token.

Exact pins use available server catalog routes with saved Claude or OpenAI
OAuth accounts, direct Claude or OpenAI API keys, or an OpenAI-compatible
profile with a bindable API key. Pass the catalog's API method, including any
OAuth label. A missing credential, unavailable route, known limit or denied
paid spend stops the turn rather than trying another account or model. This
also applies in `shadow` and `off`. Legacy `/acct pin` and `/acct hold` are
account-only routing policy controls, not exact pins.

### Header chip and gate

The daemon sends a `RoutingDecision` per decided turn. Desktop shows the footer
account chip only while something needs a look: the daemon moved the session, or
warns about its account (a warning count `⚠` and the account's name, never the
`provider:id`). With one account, or with several and nothing to report, there is
no chip: the model chip already leads with the account's icon. The chip goes once
its popover has been opened and closed. A reached limit opens the gate view with
the options of section 5.

### Settings page

`RoutingView` (wire request `routing_view`) joins `[routing]` with the measured
windows, budgets and API-key credentials for a settings UI. It performs no
network I/O and reads no key value.

### Icons, popover, account-aware picker

- **No transcript dump.** The routing table is never written into the chat. The
  Desktop popover (opened by the chip) has at most three lines: `Running on
  <account name>`, one plain reason only when a move happened (`Moved from
  claude-otter: claude-fox: 115 units would be lost at its reset in 8h`; with no move,
  the first warning if there is one), and a **Manage accounts** action that opens
  the accounts page. No table, no mode, no `paid:` line, no config note. The table
  and the notes are `/acct status` in a session (a typed command's answer replaces
  the popover's lines) and `jcode routing status` in the CLI. The only chat notice
  about a change is the single `setting_change` row `old -> new (cause)`, written
  when the account actually changes.
- **Per-account icon.** An icon exists to tell accounts of one provider apart, so
  it is shown **first** wherever the account is named (model picker rows, the
  status-bar chip, the routing popover and `routing status`, the change notices,
  and the usage views: Desktop usage sidebar, TUI info widget, `jcode usage`)
  **only when the provider has more than one account**. A provider's only account
  shows none. One predicate decides everywhere
  (`jcode_session_types::account_icon::disambiguating_icon`, fed by
  `jcode_base::routing_accounts::icon_in`); the daemon sends the resolved icon (or
  none) in `RoutingAccountView.icon`, `ModelRoute.icon` and `AccountIdentity.icon`,
  and clients show exactly what they are sent. Source: `[[routing.accounts]] icon`
  (an icon the user set stays even on a lone account), else `account_icon(label)`.
  Desktop's composer model chip leads with the serving account's icon under the
  same rule. Widths are measured in display cells (emoji are wide) and chrome rows
  must not wrap (`python3 scripts/check_tui_chrome.py`).
- **Account-aware model picker (TUI and Desktop).** A model route for a provider
  with several logins lists one entry per account (`account = "provider:label"`,
  an optional field on `ModelRoute`/`ModelRouteInfo`, omitted on the wire when
  absent so old peers keep working). The account the session runs on is marked.
  Selecting an account-specific route pins or switches the session to that
  account through the routing intents (`Pin`/`Switch`, the same as `/acct pin|switch`).

## 12b. Identity on provider usage endpoints

Rule (owner decision): usage, limit, profile and reset reads match the request
identity of the reference CLI for the same endpoint (recorded from its usage
readers), and nothing more.

- **Claude** (`/api/oauth/usage`, `/profile`, saved and session resets): headers
  `Accept: application/json, text/plain, */*`, `Content-Type: application/json`,
  `anthropic-beta: oauth-2025-04-20`, `User-Agent: claude-cli/<release> (external, cli)`
  and the bearer token. No `x-client-request-id`, no `x-app`. `<release>` is the
  release the reference CLI presents; `JCODE_CLAUDE_CODE_VERSION` overrides it. The
  endpoint decides per caller whether to evaluate saved resets (`ineligible_reason`
  `surface` / `cli_version`), which is why this identity is needed here. Inference
  keeps the honest `jcode/<version>` identity. Helper: `apply_claude_account_headers`.
- **ChatGPT/Codex** (`/wham/usage`): bearer token, `chatgpt-account-id`, and the
  client's own user agent (the reference CLI sends its own name, jcode sends `jcode/<version>`).
- **Cursor** (Connect RPC on `api2.cursor.sh`): bearer token, `Connect-Protocol-Version: 1`,
  JSON content type; no user-agent override.

## 13. Verify this doc

```sh
# defaults and ranges
rg -n "impl Default for (RoutingConfig|AccountConfig|BudgetConfig|EgressConfig|ProviderConfig)" -A22 \
  crates/jcode-routing-policy/src/config.rs crates/jcode-config-types/src/runtime/provider.rs
rg -n "enum CrossProviderFailoverMode" -A8 crates/jcode-config-types/src/runtime/update_policy.rs
# engine, strategy, state, economics
JUSTRUST_TEST_PARALLEL=0 justrust test -p jcode-routing-policy --lib
JUSTRUST_TEST_PARALLEL=0 justrust test -p jcode-routing-meters --lib
JUSTRUST_TEST_PARALLEL=0 justrust test -p jcode-session-types --lib -- routing_acct
JUSTRUST_TEST_PARALLEL=0 justrust test -p jcode-base --lib -- routing_service routing_view routing_meters
# live view of the policy you configured
jcode routing status --json
jcode auth keys list --json
# isolated daemons (own socket and home, fixture provider; run in CI): off, shadow, auto, gate,
# block, 429 re-decision, restart and resume, warm sessions at 70% and 99%
JUSTRUST_TEST_PARALLEL=0 justrust test --test routing_acceptance
python3 scripts/check_tui_chrome.py
```
