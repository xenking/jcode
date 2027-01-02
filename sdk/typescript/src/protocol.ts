/**
 * Wire types for the jcode harness API (protocol v1).
 *
 * Mirrors `crates/jcode-harness-api` exactly: request tags live under `req`,
 * event tags under `ev`, and every frame carries `v`. Keep this file in sync
 * with the Rust enums; `test/schema-parity.test.ts` fails the build if the
 * tag sets drift apart.
 */

export const API_VERSION_MAJOR = 1;
export const API_VERSION_MINOR = 37;
export const PROJECT_MCP = "project_mcp_v1";
export const SESSION_GIT_HEAD = "session_git_head_v1";
export const SESSION_GIT_VIEW = "session_git_view_v1";
export const SESSION_GIT_INDEX = "session_git_index_v1";
export const SESSION_FILE_REPLACE = "session_file_replace_v1";
/** `close_session` answers `session_closed`. */
export const SESSION_CLOSE_CAPABILITY = "session_close";
/** History rows carry stable `HistoryMessage.id` identities. */
export const HISTORY_ROW_IDS_CAPABILITY = "history_row_ids";
/** Raw bounded pages may include timing metadata keyed to a visible user row. */
export const HISTORY_TRACE_CAPABILITY = "history_trace_v1";
export const MAX_HISTORY_ATTEMPTS = 512;
/** The bridge can run the daemon's dictation backend on uploaded audio. */
export const TRANSCRIBE_CAPABILITY = "transcribe_v1";
export const TRANSCRIBE_STREAM_CAPABILITY = "transcribe_stream_v1";
export const REPLY_ATTACHMENTS_CAPABILITY = "reply_attachments_v1";
export const MAX_TRANSCRIBE_STREAM_SAMPLES = 16_000;
/** Largest WAV (decoded) `transcribe_audio` accepts. */
export const MAX_TRANSCRIBE_WAV_BYTES = 10 * 1024 * 1024;
export const SIDE_QUESTIONS_CAPABILITY = "side_questions_v1";
/** Routing events, gate answers, intents and the routing view. */
export const ROUTING_CAPABILITY = "routing_v1";
export const ROUTE_PIN_CAPABILITY = "route_pin_v1";
export const USAGE_STATS_CAPABILITY = "usage_stats";

export type SessionGitAction =
  | { kind: "status" }
  | { kind: "diff"; path: string; staged: boolean; expected_head: string }
  | { kind: "stage"; path: string; status: string; expected_head: string }
  | { kind: "unstage"; path: string; status: string; expected_head: string };

export interface SessionGitChange {
  path: string;
  status: string;
}

export type SessionGitResult =
  | { kind: "status"; branch: string | null; head: string; changes: SessionGitChange[]; omitted?: number }
  | { kind: "diff"; patch: string; head: string };

export interface PromptPreview {
  ordinal: number;
  text: string;
  truncated?: boolean;
  ask?: boolean;
}

/** The last time a keepalive request warmed a cached prefix. */
export interface CacheKeepaliveHit {
  at_ms: number;
  model: string;
  ttl_secs: number;
  cached_tokens: number;
}

/** Keepalive spend, separate from turn usage. */
export interface CacheKeepaliveUsage {
  attempted: number;
  warmed: number;
  /** Public-rate equivalent, including for subscription requests. */
  cost_micros: number;
  /** Worst-case reservations for requests without a definitive usage response. */
  unconfirmed_micros: number;
  last_hit?: CacheKeepaliveHit;
}

/** The held route and its optional measured limit. */
export interface RoutingGateLimit {
  account: string;
  model: string;
  provider: string;
  window?: string;
  used_percent?: number;
  threshold_percent?: number;
}

/** The daemon accepted Wait. Both timestamps are Unix seconds. */
export interface RoutingGateWait {
  resets_at: number;
  recheck_at: number;
}

export interface RoutingGateTarget {
  model: string;
  provider: string;
  paid: boolean;
}

/** One way out of a routing gate. */
export type RoutingGateOption =
  | { kind: "switch"; account: string; detail: string; target?: RoutingGateTarget }
  /** Compact on the warm current account, then move to `account`. */
  | { kind: "compact_switch"; account: string; detail: string; target?: RoutingGateTarget }
  /** Redeem a reset grant on `account` and stay; it lapses at `expires_at`. */
  | { kind: "redeem_reset"; account: string; expires_at: number }
  /** Wait for the limit window to reset (unix seconds). */
  | { kind: "wait_until"; resets_at: number }
  | { kind: "ack"; account: string };

/** The answer to a gate: move, hold the turn, keep spending, or drop it. */
export type RoutingGateChoice =
  | { kind: "switch"; account: string }
  | { kind: "compact_switch"; account: string }
  | { kind: "redeem_reset" }
  | { kind: "wait" }
  | { kind: "ack"; minutes: number }
  | { kind: "cancel" };

/**
 * A human routing intent. Session-scoped actions (pin, switch, unstick) apply
 * to the session the request names. An omitted `account` clears the pin or switch.
 */
export type RoutingIntentAction =
  | { action: "status" }
  | { action: "pin"; account?: string }
  | { action: "switch"; account?: string }
  | { action: "hold"; account?: string; minutes?: number }
  | { action: "ack"; account: string; minutes?: number }
  /** `auto`, `off`, or a duration such as `2h`. */
  | { action: "paid"; mode: string }
  | { action: "unstick" };

export interface ModelAccountRoute {
  model: string;
  provider: string;
  api_method: string;
  account: string;
}

export type RoutePinAction =
  | ({ action: "pin_route"; duration_secs?: number } & ModelAccountRoute)
  | { action: "unpin_route" }
  | { action: "route_pin_status" }
  | ({ action: "pin_route_for_server"; duration_secs: number } & ModelAccountRoute)
  | { action: "unpin_route_for_server" }
  | { action: "route_pin_status_for_server" };

export interface RoutingRoutePin extends ModelAccountRoute {
  scope: "session" | "server";
  /** Unix time in seconds, omitted for a pin without a deadline. */
  expires_at?: number;
}

/** A usage window of an account. Unreadable meters are absent, never zero. */
export interface RoutingWindowView {
  /** `5h`, `1w`, `month`, ... (a week is `1w`, never `7d`). */
  window: string;
  unit: "percent" | "usd" | "credits" | "tokens";
  used: number;
  limit?: number;
  /** Unix seconds. */
  resets_at?: number;
  model_class?: string;
}

export interface RoutingAccountView {
  /** `provider` or `provider:label`. */
  id: string;
  kind: "subscription" | "credits" | "metered";
  /** Flat priority or the `default` entry of a per-class map. Lower wins. */
  priority?: number;
  class_priority?: Record<string, number>;
  models?: string[];
  egress?: string;
  on_limit: "switch" | "ask" | "block";
  windows?: RoutingWindowView[];
  /** Absolute capacity the router ranks by. Absent on hosts that predate it. */
  capacity?: RoutingCapacityView;
}

/** One unit is one API-equivalent USD. */
export interface RoutingCapacityView {
  /** Configured or plan multiplier, `20` for a Max 20x plan. */
  multiplier: number;
  /** This account's measured USD per percent. */
  measured_scale?: number;
  /** USD per percent the router uses for room and throughput. */
  effective_scale: number;
  /** `measured`, `derived from <accounts>` or `plan default`. */
  scale_source: string;
  room_units?: number;
  /** Unix seconds the room stops being worth anything. */
  deadline?: number;
  deadline_kind?: "reset" | "grant";
  absorb_units?: number;
  /** Room is at least what can be spent before the deadline. */
  use_or_lose?: boolean;
}

export interface RoutingBudgetView {
  name: string;
  scope_kind: "account" | "provider" | "model";
  scope: string;
  meter: "provider" | "ledger";
  window: string;
  unit: "percent" | "usd" | "credits" | "tokens";
  warn?: number;
  limit: number;
  action: "audit" | "switch" | "ask" | "block";
  /** Usage in `unit`. Absent when the meter is unreadable. */
  used?: number;
}

/** One API key by label. Never carries the key. */
export interface RoutingKeyView {
  account: string;
  label?: string;
  source: "default" | "stored" | "key_command";
  /** Requests use this key right now. */
  active: boolean;
  /** A routing account is configured for it. */
  routed: boolean;
  windows?: RoutingWindowView[];
}

export interface RoutingApiKeyView {
  provider: string;
  keys: RoutingKeyView[];
}

/** One Desktop state entry. `value` is absent for a deletion. */
export interface DesktopStateEntry {
  key: string;
  rev: number;
  value?: unknown;
}

export interface DesktopStateChange {
  key: string;
  value?: unknown;
}

export type DesktopStateRejection = "invalid" | "too_large" | "unavailable";

export interface DirectoryEntry {
  path: string;
  is_dir: boolean;
}

export type FileReferenceKind = "text" | "image" | "directory";

export type FileReferenceResolution =
  | { status: "found"; path: string; kind: FileReferenceKind; line?: number }
  | { status: "missing" }
  | { status: "ambiguous" };

export type FileReferencePreview =
  | { kind: "text"; content: string }
  | { kind: "image"; media_type: string; data: string }
  | { kind: "directory"; entries: DirectoryEntry[]; truncated: boolean };

export interface RemoteProviderUsage {
  provider_name: string;
  limits: { name: string; usage_percent: number; resets_at: string | null }[];
  account: {
    provider: string; label: string; display_name: string; kind: "subscription" | "credits" | "metered";
    active: boolean; name?: string; email?: string; plan?: string; icon?: string;
  } | null;
  credits: {
    state: "known" | "unknown"; unit: "credits" | "usd"; unlimited: boolean;
    balance?: number; used?: number; limit?: number; bonus?: number; resets_at?: string;
    on_demand?: { used?: number; limit?: number };
  } | null;
  error: boolean;
}

export interface UsageStatsQuery {
  /** Inclusive UTC Unix milliseconds. */
  since_ms?: number;
  /** Exclusive UTC Unix milliseconds. */
  until_ms?: number;
  session_ids?: string[];
  group_by_session?: boolean;
}

export interface UsageTotals {
  requests: number;
  input_tokens: number;
  output_tokens: number;
  cache_read_tokens: number;
  cache_write_tokens: number;
  cache_write_reported_requests: number;
  cost_micros: number | null;
  priced_requests: number;
  estimated_cost_requests: number;
  cache_hit_ratio: number | null;
}

export interface UsageStats {
  total: UsageTotals;
  by_model: { provider: string; model: string; totals: UsageTotals }[];
  by_session: { session_id: string; provider: string; model: string; totals: UsageTotals }[];
}

export interface AccountUsageSnapshot {
  label: string;
  email: string | null;
  exhausted: boolean;
  primary_label: string | null;
  five_hour_ratio: number | null;
  secondary_label: string | null;
  seven_day_ratio: number | null;
  resets_at: string | null;
  error: string | null;
  additional_windows?: { label: string; usage_ratio: number; resets_at: string | null }[];
  banked_resets?: number;
  banked_usable?: number;
  banked_cached_source?: string;
  banked_expires_at?: string;
  banked_next_at?: string;
}

/** The routing configuration with live usage, for a settings page. */
export interface RoutingView {
  mode: "off" | "shadow" | "auto";
  paid: "auto" | "off";
  /** Configuration problems. The rest of the view still loads. */
  problems?: string[];
  accounts?: RoutingAccountView[];
  budgets?: RoutingBudgetView[];
  api_keys?: RoutingApiKeyView[];
}

export type RuntimeCommand = "mode" | "skills" | "context" | "info" | "cache" | "memory" | "swarm" | "agents" | "subagent_model" | "autoreview" | "autojudge" | "transport" | "fast" | "telemetry" | "subscription" | "overnight" | "productivity" | "usage" | "usage_stats" | "initiatives" | "premium" | "provider_test_coverage" | "refresh_model_list" | "continue" | "resume_all" | "remote" | "server_reload" | "review" | "judge" | "subagent" | "auth" | "logout" | "background_output" | "stored_result" | "skill_suggestion" | "followup_policy" | "worker_budget" | "persistent_budget";

export interface SessionFollowupPolicy {
  todo_reminders: boolean;
  auto_poke: boolean;
  todo_gate_digest: boolean;
}

export type PermissionDecision = "allow" | "allow_always" | "deny";

export type ErrorCode =
  | "unsupported_version"
  | "unknown_request"
  | "unknown_session"
  | "session_busy"
  | "unknown_skill"
  | "invalid_request"
  | "internal"
  | "ask_not_pending"
  | "ask_revision_changed"
  | "ask_field_invalid"
  | "transcription_not_configured"
  | "transcription_unavailable"
  | "transcription_timeout"
  | "audio_too_large"
  | "permission_denied";

/** Cumulative built-in file-tool changes, not net worktree diff. */
export interface SessionEditStats {
  added: number;
  removed: number;
  approximate: boolean;
}

export interface SessionCatalogContext {
  model?: string;
  reasoning_effort?: string;
  modes?: string[];
  /** Estimated prompt-cache expiry in Unix milliseconds, not a guaranteed hit. */
  cache_expires_at_ms?: number;
  activity?: {
    origin: "user" | "agent";
    /** Last persisted assistant message in Unix milliseconds. */
    last_agent_activity_at_ms?: number;
  };
}

export interface SessionInfo {
  edit_stats?: SessionEditStats;
  context?: SessionCatalogContext;
  session_id: string;
  /** Swarm owner, never the transcript's ordinary fork parent. */
  parent_session_id?: string;
  /** Stable task/role label, separate from the canonical display title. */
  agent_label?: string;
  /** Effective authority saved when the worker was spawned. */
  spawn_grant?: SpawnGrant;
  /** Last persisted swarm lifecycle status, not connection status. */
  swarm_status?: string;
  working_dir?: string;
  title?: string;
  status: string;
  /** Whether a user client is attached. Omitted by older servers, meaning false. */
  user_connected?: boolean;
  /** Approximate size of the stored transcript, in bytes. */
  transcript_bytes?: number;
  archived?: boolean;
  archived_at_ms?: number;
}

/** Durable child session in a parent's BTW history, not a message-tree entry. */
export interface SideQuestionTopic {
  session_id: string;
  parent_session_id: string;
  created_at_ms: number;
  /** Raw transcript offset. Not an index into rendered getHistory results. */
  message_start?: number;
  /** The child's last persisted model selection. Reading it does not attach a runtime. */
  context?: SessionCatalogContext;
}

export interface SpawnRights {
  depth: number;
  max_agents: number;
  profiles?: string[];
  models?: string[];
}

export interface SpawnGrantEdit {
  rights: SpawnRights;
  tool_calls?: number;
  runtime_secs?: number;
}

export interface SpawnGrant {
  modes?: string[];
  profile?: string;
  tools?: string[];
  exclude_tools?: string[];
  spawn?: SpawnRights;
  limits?: { requests?: number; tool_calls?: number; runtime_secs?: number; cost_usd_milli?: number; context_tokens?: number };
  /** Daemon-derived effective model and effort ceiling. */
  model_policy?: { route_allowlists?: string[][]; effort_cap?: string };
}

/** Live lifecycle fact from one daemon publication. */
export interface SwarmMemberInfo {
  session_id: string;
  status: string;
  parent_session_id?: string;
  agent_label?: string;
  spawn_grant?: SpawnGrant;
  model?: string;
  provider?: string;
  effort?: string;
  /** A requested route awaiting the next safe provider request. */
  pending_model?: string;
}

/** One supported seat in a federated swarm roster snapshot. */
export interface RosterSnapshot {
  session_id: string;
  rows: RosterRow[];
}

export interface RosterRow {
  seat_id: string;
  address: string;
  host: string;
  execution: RosterExecution | null;
  link: RosterLink;
  path: RosterPath | null;
  last_seen_unix_ms: number | null;
  gap: RosterCursorRange | null;
  history_hole: RosterCursorRange | null;
  stop: RosterStop | null;
  hosted_here: boolean;
  coordinator: string | null;
}

export interface RosterCursorRange {
  first: number;
  last: number;
}

export interface RosterExecution {
  lifecycle: RosterLifecycle;
  source_cursor: number;
}

export type RosterLifecycle =
  | { status: "idle" }
  | { status: "running" }
  | { status: "waiting" }
  | { status: "blocked" }
  | { status: "completed" }
  | { status: "failed" }
  | { status: "stopped"; proof_op: string };

export type RosterLink = "local" | "connecting" | "connected" | "unreachable";

export type RosterPath = "direct" | "relayed";

export type RosterStop = { status: "pending" } | { status: "refused"; detail: string };

/** What a session's own record says: model, effort, spend and live phase. */
export interface WorkerMeta {
  model?: string;
  provider?: string;
  effort?: string;
  /** Provider-reported prompt tokens, summed over the session. */
  input_tokens?: number;
  output_tokens?: number;
  cache_read_tokens?: number;
  cache_creation_tokens?: number;
  usage_stats?: UsageTotals;
  phase?: "thinking" | "tool" | "waiting" | "idle";
  /** Tool the worker is running, when `phase` is "tool". */
  tool?: string;
  /** Unix epoch millis of the newest message. */
  last_activity_ms?: number;
}

/** Tracked turns with a persisted response, separate from historical picker selections. */
export interface ModelUsage {
  count: number;
  last_used_unix_secs?: number | null;
  tracking_started_unix_secs?: number | null;
  selection_count: number;
  last_selected_unix_secs?: number | null;
}

/** Best-first usage ordering. Apply search relevance first and stable identity last. */
export function compareModelUsage(a?: ModelUsage | null, b?: ModelUsage | null): number {
  if (!a || !b) return a ? -1 : b ? 1 : 0;
  return b.count - a.count
    || (b.last_used_unix_secs ?? -1) - (a.last_used_unix_secs ?? -1)
    || b.selection_count - a.selection_count
    || (b.last_selected_unix_secs ?? -1) - (a.last_selected_unix_secs ?? -1);
}

export type SpeedMode = "standard" | "fast" | "ultrafast";
export type SpeedAvailability = "available" | "unknown" | "unavailable";

export interface SpeedOption {
  mode: SpeedMode;
  availability: SpeedAvailability;
  reason?: string;
}

export interface ModelRouteInfo {
  model: string;
  provider: string;
  api_method: string;
  available: boolean;
  detail: string;
  usage?: ModelUsage;
  speed_options?: SpeedOption[];
}

export interface TextMatch {
  path: string;
  line: number;
  column: number;
  preview: string;
}

/** Which half of the corpus a global-search hit came from. */
export type SessionSearchRole = "title" | "user" | "assistant";

/** A highlighted span of `SessionSearchHit.snippet`, in char indices. */
export interface SessionSearchHighlight {
  start: number;
  end: number;
}

/** One matching session title or transcript message. */
export interface SessionSearchHit {
  session_id: string;
  title: string;
  role: SessionSearchRole;
  snippet: string;
  highlights: SessionSearchHighlight[];
  /** Unix epoch milliseconds: the message time, or the session's last activity. */
  timestamp_ms: number;
  message_id?: string;
}

/** A session's persisted todo state, as read by the follow-up policy.
 * Todos, plan, goals, and observations use the runtime's todo schema. */
export interface TodoSnapshot {
  todos: Array<Record<string, unknown>>;
  plan: Record<string, unknown>;
  goals: Array<Record<string, unknown>>;
  gate_observations: Array<Record<string, unknown>>;
  long_session_review_due: boolean;
  /** Session-scoped background task IDs still running. Absent on older servers. */
  running_background_tasks?: string[];
  /** A wake-enabled swarm await is pending; absent on older bridges. */
  pending_swarm_await?: boolean;
}

/** Persistent effects of a follow-up decision. */
export interface TodoEffects {
  clear_gate_observations?: boolean;
  mark_long_session_review_delivered?: boolean;
}

/** Provider-reported portions of cache_creation_input, not additional tokens. */
export interface CacheWriteTtls {
  five_minutes: number;
  one_hour: number;
}

/** API-equivalent estimate for one provider response, not a bill. `nanos` is a
 * decimal u64 string (billionths of a US dollar), never a JS number. */
export type UsagePricingStatus =
  | { status: "metered"; nanos: string }
  | { status: "unpriced" }
  | { status: "partial" };

/** Durable usage summed over all assistant rounds in one completed user turn.
 * Missing metrics are unknown, not zero. Cache accounting differs by provider.
 * Restored duration is currently unavailable. */
export interface ResponseStats {
  duration_secs?: number;
  input_tokens?: number;
  output_tokens?: number;
  /** Complete sum of normalized prompts, already including cache reads and writes. */
  prompt_tokens?: number;
  /** Complete sum of stored API-equivalent estimates, decimal u64 in billionths of a US dollar. */
  metered_cost_nanos?: string;
  cache_read_tokens?: number;
  cache_creation_tokens?: number;
}

/** One persisted response. The prompt already includes reads and writes.
 * Metered cost is the stored API-equivalent estimate in billionths of USD. */
export interface HistoryUsage {
  request_id?: string;
  provider?: string;
  model?: string;
  prompt_tokens?: number;
  output_tokens?: number;
  cache_read_tokens?: number;
  metered_cost_nanos?: string;
  /** Host estimate for subscription usage. Never a metered debit. */
  api_equivalent_nanos?: string;
}
export interface HistoryAttempt {
  round: number;
  attempt: number;
  started_at_ms: number;
  duration_ms: number;
  cancelled?: boolean;
  usage?: HistoryUsage;
}
export interface HistoryTrace {
  version: 1;
  turn_row_id: string;
  turn_ordinal: number;
  /** UTC milliseconds measured alongside this result's tool.duration_ms. */
  tool_started_at_ms?: number;
  attempts?: HistoryAttempt[];
  omitted_attempts?: number;
}
export interface HistoryFragment { index: number; start: number; total: number; text: string }

/** SHA-256 bytes of the row's role, a zero byte, and its trimmed UTF-8 text. */
export interface RewindAnchor {
  selected: readonly number[];
  before?: readonly number[] | null;
  after?: readonly number[] | null;
}

export interface HistoryMessage {
  /** Stable row identity: `<session_id>:<stored_message.id>:<stored_timestamp_ms|none>:<duplicate_ordinal>:<row_ordinal>`.
   * Unique within a session even when stored ids/keys repeat or are empty, and unchanged for a stored
   * row across fetches, restart insertions and compaction. Absent on display-only rows with no canonical
   * rendered origin and from older servers. */
  id?: string;
  /** Delivery metadata, not evidence of authenticated approval. */
  author?: MessageAuthor;
  /** Only on the final assistant row. Preview/old-server history may omit it. */
  response_stats?: ResponseStats;
  /** "user" | "assistant" | "tool" */
  role: string;
  content: string;
  attachments?: StoredAttachment[];
  tool?: HistoryTool;
  /** On a "system" row recording an ask an attached client opened. */
  ask?: AskRecord;
  /** On "memory" rows and `memory` tool rows: the entries read or written. */
  memory?: MemoryDisplay;
}

export type MemoryDisplayAction =
  | "auto_recalled"
  | "recalled"
  | "searched"
  | "listed"
  | "related"
  | "saved"
  | "tagged"
  | "linked"
  | "forgot";

/** Display-only entries of one memory operation. Draw entries from `items`;
 * never split the model-visible text into entries. */
export interface MemoryDisplay {
  action: MemoryDisplayAction;
  query?: string;
  items?: MemoryDisplayItem[];
}

export interface MemoryDisplayItem {
  id?: string;
  /** `fact`, `preference`, `correction`, `entity` or a custom name. */
  category?: string;
  /** Markdown. */
  content?: string;
  tags?: string[];
  updated_at?: string;
  scope?: string;
  /** 0 to 100. */
  relevance?: number;
}

export type CodemodeStatus = "success" | "error";

export interface CodemodeCall {
  external?: boolean;
  tool: string;
  action?: string;
  actor?: string;
  target?: string;
  direction?: "outbound";
  /** `running` appears only in live `tool_receipts` snapshots. */
  status: CodemodeStatus | "interrupted" | "running";
  duration_ms: number;
  preview?: string;
  diagnostic?: string;
  /** The inner call's own intent, redacted and single-line. */
  intent?: string;
  /** The inner call's primary argument (command, query or path). */
  subject?: { key: string; value: string };
  /** Unix epoch milliseconds when the inner call was dispatched. */
  started_at_ms?: number;
}

export interface HistoryTool {
  /** This wait is a receipt for an answer already represented by its opener. */
  ask_receipt?: boolean;
  id: string;
  name: string;
  input?: unknown;
  duration_ms?: number;
  is_error?: boolean;
  codemode_status?: CodemodeStatus;
  codemode_calls?: CodemodeCall[];
  codemode_calls_omitted?: number;
  report_body_bytes?: number;
}

export type RenderedImageSource =
  | { kind: "user_input" }
  | { kind: "tool_result"; tool_name: string }
  | { kind: "other"; role: string };

export type RenderedImageAnchor =
  | { kind: "tool_call"; id: string }
  | { kind: "user_prompt"; ordinal: number };

export interface SessionImageRef {
  image_id: string;
  /** One-based image number in the complete session. */
  ordinal: number;
}

export interface RenderedImage {
  media_type: string;
  data: string;
  label?: string;
  source: RenderedImageSource;
  anchor?: RenderedImageAnchor;
  /** Insert before this History.messages index (including hidden rows). Length means append. */
  history_message_index?: number;
  session_image?: SessionImageRef;
}

/** Image or video bytes encoded with standard base64, without a data URL prefix. */
export type MediaAttachment = [mediaType: string, base64Data: string];

/** Original name retained for compatibility. */
export type ImageAttachment = MediaAttachment;

export type Attachment =
  | { type: "file"; name: string; mime: string; size: number; data: string; path?: never }
  | { type: "file"; name: string; mime: string; size: number; path: string; data?: never }
  | { type: "pasted_text"; text: string };

export type ReplyTarget =
  | { kind: "other"; question: number }
  | { kind: "comment"; question: number; option: string }
  | { kind: "field"; bind: string };

/** Questions and [#file N] count from 1. Each target has its own file numbering. */
export interface ReplyAttachment {
  target: ReplyTarget;
  file: Extract<Attachment, { type: "file"; data: string }>;
}

export type AttachedReply =
  | { kind: "ask"; request_id: string; response: AskResponse }
  | { kind: "applet"; instance: string; revision: number; action: AppletAction; state: Record<string, unknown>; source_key?: string };

export type StoredAttachment =
  | { type: "file"; name: string; mime: string; size: number; path?: string }
  | { type: "pasted_text"; text: string };

export type MemoryState =
  | "idle" | "embedding"
  | { sidecar_checking: { count: number } }
  | { found_relevant: { count: number } }
  | { extracting: { reason: string } }
  | { maintaining: { phase: string } }
  | { tool_action: { action: string; detail: string } };

type MemoryStepStatus = "pending" | "running" | "done" | "error" | "skipped";
type MemoryStepResult = { summary: string; latency_ms: number };

/** Pending skill suggestion and pinned-mode states. See docs/SKILL_SUGGESTIONS.md. */
export interface SkillAdvice {
  suggestion: SkillSuggestion | null;
  mode_states: ModeState[];
  muted: boolean;
}

export interface SkillSuggestion {
  id: string;
  skill: string;
  reason: string;
  is_mode: boolean;
}

export interface ModeState {
  mode: string;
  state: string;
  label: string;
  icon?: string;
  source: "todo" | "judge";
}

export interface MemoryActivitySnapshot {
  state: MemoryState;
  state_age_ms: number;
  pipeline?: {
    search: MemoryStepStatus;
    search_result?: MemoryStepResult;
    verify: MemoryStepStatus;
    verify_result?: MemoryStepResult;
    verify_progress?: [number, number];
    inject: MemoryStepStatus;
    inject_result?: MemoryStepResult;
    maintain: MemoryStepStatus;
    maintain_result?: MemoryStepResult;
  };
}

/** Delivery point of a daemon-owned prompt. */
export type QueuedPromptMode = "steer" | "after_yield";

export type RolloutHoldPhase = "checkpointing";

export interface RolloutBlocker {
  session_id: string;
  turn_age_secs: number | null;
}

export interface RolloutAdmissionHold {
  rollout_id: string;
  phase: RolloutHoldPhase;
  blockers: RolloutBlocker[];
  deadline_unix_ms: number;
  cancellable: boolean;
}
export type QueuedPromptRemovalOutcome = "removed" | "in_flight" | "already_delivered" | "not_found";
export type QueuedPromptEditOutcome = "edited" | "in_flight" | "already_delivered" | "not_found";
export type MessageAuthor = { kind: "human" } | { kind: "agent"; session: string } | { kind: "automation"; source: string };

export interface QueuedPrompt {
  author?: MessageAuthor;
  client_id: string;
  content: string;
  images?: ImageAttachment[];
  attachments?: Attachment[];
  mode: QueuedPromptMode;
  active_skill?: string;
}

/** A tool definition exposed to the model. */
export interface SessionToolDefinition {
  name: string;
  description: string;
  parameters: Record<string, unknown>;
}

/** Wire-level session tool policy. Callback functions never cross the wire. */
export interface ToolConfiguration {
  enabled?: string[] | null;
  disabled?: string[];
  custom?: SessionToolDefinition[];
}

export interface BackgroundTaskProgress {
  kind: "determinate" | "indeterminate";
  percent: number | null;
  message: string | null;
  current: number | null;
  total: number | null;
  unit: string | null;
  eta_seconds: number | null;
  updated_at: string;
  source: "reported" | "parsed_output" | "heuristic";
}

export interface BackgroundTaskSummary {
  task_id: string;
  label: string;
  status: "running" | "completed" | "superseded" | "failed" | "interrupted";
  started_at: string;
  duration_secs?: number;
  stalled: boolean;
  can_cancel: boolean;
  progress?: BackgroundTaskProgress;
  error?: string;
  exit_code?: number;
  cancelled?: boolean;
  last_output_line?: string;
}

export interface BackgroundTaskOutput {
  task_id: string;
  tail: string;
  truncated: boolean;
}

export type ProjectMcpAction =
  | { op: "list" }
  | { op: "server"; name: string; revision: string; command:
    | { kind: "startup"; enabled: boolean }
    | { kind: "refresh" }
    | { kind: "lookup" | "preview"; uri: string } };
export type ProjectMcpCatalog = {
  servers: Array<{
    name: string; enabled: boolean; transport: string; revision: string;
    tools: { name: string; description: string }[];
    skills: { name: string; description: string; uri: string; dynamic: boolean }[];
  }>;
  notice: string | null;
  preview: { uri: string; server: string; text: string; receipt: string } | null;
};

export type ApiRequest =
  | { req: "project_mcp"; session_id: string; action: ProjectMcpAction }
  | { req: "list_draft_models" }
  | { req: "list_draft_skills"; working_dir?: string }
  | { req: "watch_background_tasks"; session_id: string; task_id?: string }
  | { req: "cancel_background_task"; session_id: string; task_id: string }
  | { req: "hello"; min_version: number; max_version: number; client: string; supports_user_response?: boolean; supports_applets?: boolean; supports_session_busy?: boolean; supports_inline_html?: boolean; supports_tool_output_delta?: boolean }
  | { req: "list_project_directories"; directory: string }
  | { req: "list_sessions"; include_archived?: boolean; limit?: number }
  | { req: "resolve_sessions"; session_ids: string[] }
  | { req: "archive_session"; session_id: string }
  | { req: "restore_session"; session_id: string }
  | { req: "set_retention_policy"; archive_after_days?: number }
  | { req: "create_session"; agent_started?: boolean; working_dir?: string; system_prompt?: string; read_only?: boolean; tool_allowlist?: string[]; followup_policy?: SessionFollowupPolicy }
  | { req: "attach_session"; session_id: string }
  | { req: "fork_session"; session_id: string }
  | { req: "fork_side_question"; session_id: string }
  | { req: "list_side_questions"; parent_session_id: string }
  | { req: "get_side_question_history"; session_id: string }
  | { req: "promote_side_question"; session_id: string }
  | { req: "transfer_session"; session_id: string }
  | { req: "detach_session"; session_id: string }
  | { req: "close_session"; session_id: string }
  | { req: "configure_tools"; session_id: string; tools: ToolConfiguration }
  | { req: "list_tools"; session_id: string }
  | { req: "tool_result"; session_id: string; call_id: string; output: string; error?: string }
  | {
      req: "send_message";
      session_id: string;
      content: string;
      images?: MediaAttachment[];
      attachments?: Attachment[];
      no_reply?: boolean;
      resume_cache_pause?: boolean;
      system_reminder?: string;
    }
  | { req: "send_skill_message"; session_id: string; content: string; active_skill: string; system_reminder?: string; images?: ImageAttachment[]; attachments?: Attachment[]; resume_cache_pause?: boolean }
  | { req: "cancel"; session_id: string }
  | { req: "retry_egress"; session_id: string }
  | { req: "force_stop_turn"; session_id: string }
  | {
      req: "soft_interrupt";
      session_id: string;
      content: string;
      images?: MediaAttachment[];
      urgent?: boolean;
      /** Opaque id echoed in `soft_interrupt_injected` and accepted by a filtered cancel. */
      client_id?: string;
    }
  | { req: "queue_prompt"; session_id: string; client_id: string; content: string; images?: ImageAttachment[]; attachments?: Attachment[]; mode: QueuedPromptMode; author?: MessageAuthor; system_reminder?: string; active_skill?: string; run_skill?: string }
  | { req: "edit_queued_prompt"; session_id: string; client_id: string; prompt_id: string; content: string; images?: ImageAttachment[]; attachments?: Attachment[] }
  | { req: "set_queued_prompt_editing"; session_id: string; client_id: string; prompt_id: string; editing: boolean }
  | { req: "set_queued_prompt_mode"; session_id: string; client_id: string; mode: QueuedPromptMode }
  | { req: "interrupt_queued_prompt"; session_id: string; client_id: string }
  | { req: "interrupt_queued_prompts"; session_id: string; ids: string[] }
  | { req: "cancel_rollout"; session_id: string; rollout_id: string }
  | { req: "get_queued_prompts"; session_id: string }
  | { req: "remove_queued_prompt"; session_id: string; client_id: string; prompt_id: string }
  | { req: "reorder_queued_prompts"; session_id: string; client_id: string; order: string[] }
  | { req: "get_history"; session_id: string }
  | { req: "get_compacted_history"; session_id: string; visible_messages: number }
  | { req: "get_history_page"; session_id: string; before: string | null; limit: number; compact_error_runs?: boolean; clean_chat?: boolean }
  | { req: "get_history_image_chunk"; session_id: string; key: string; offset: number }
  | { req: "get_prompt_previews"; session_id: string; from: number; limit: number }
  | { req: "list_session_images"; session_id: string }
  | { req: "get_session_image"; session_id: string; image_id: string; offset: number }
  | { req: "session_context_breakdown"; session_id?: string | null; model?: string | null; cwd?: string | null; summary_only?: boolean; include_snapcompact?: boolean }
  | { req: "session_shake_tools"; session_id: string; action: ShakeToolsAction }
  | { req: "peek_session"; session_id: string; limit?: number }
  | { req: "clear"; session_id: string }
  | { req: "rewind"; session_id: string; message_index: number }
  | { req: "rewind_transcript"; session_id: string; target: RewindAnchor }
  | {
      req: "ask_response";
      session_id: string;
      request_id: string;
      /** Omit answers to decline. */
      response: AskResponse;
    }
  | {
      req: "reply_with_attachments";
      session_id: string;
      reply: AttachedReply;
      attachments: ReplyAttachment[];
    }
  | {
      /** Put an ask in front of a person in the session for this client, with no model turn. Requires `client_asks`. */
      req: "open_client_ask";
      session_id: string;
      opened_by: AskOpener;
      questions?: AskQuestion[];
      body?: AskBody;
    }
  | {
      req: "update_client_ask";
      session_id: string;
      request_id: string;
      questions?: AskQuestion[];
      body?: AskBody;
      clear_body?: boolean;
    }
  | { req: "withdraw_client_ask"; session_id: string; request_id: string; reason: string }
  | { req: "list_client_asks"; session_id: string }
  | {
      req: "permission_response";
      session_id: string;
      request_id: string;
      decision: PermissionDecision;
    }
  | { req: "list_models"; session_id: string }
  | { req: "get_runtime_info"; session_id: string }
  | { req: "runtime_command"; session_id: string; command: RuntimeCommand; args?: string[] }
  | { req: "set_api_key"; provider: string; api_key: string }
  | { req: "notify_auth_changed"; provider: string }
  | { req: "invalidate_usage"; provider: string; account_label?: string }
  | { req: "clear_api_key"; provider: string }
  | { req: "session_git_head"; session_id: string }
  | { req: "session_git"; session_id: string; action: SessionGitAction }
  | { req: "replace_session_file"; session_id: string; path: string; expected_sha256: string; content?: string }
  | { req: "read_file"; session_id: string; path: string; max_bytes?: number }
  | { req: "resolve_file_references"; session_id: string; references: string[] }
  | { req: "open_file_reference"; session_id: string; path: string }
  | { req: "list_directory"; session_id: string; path: string }
  | { req: "find_files"; session_id: string; query: string; limit?: number }
  | { req: "search_text"; session_id: string; query: string; path?: string; limit?: number }
  | { req: "file_status"; session_id: string; path: string }
  | { req: "get_todo_state"; session_id: string }
  | { req: "ack_todo_follow_up"; session_id: string; effects: TodoEffects }
  | { req: "set_model"; session_id: string; model: string }
  | { req: "cancel_pending_model"; session_id: string }
  | { req: "set_context_cap"; session_id: string; max_context_tokens: number | null }
  | { req: "set_compaction_threshold"; session_id: string; threshold_tokens: number | null }
  | { req: "routing_gate_answer"; session_id: string; gate_id: string; choice: RoutingGateChoice }
  | { req: "routing_intent"; session_id: string; action: RoutingIntentAction | RoutePinAction }
  | { req: "get_routing_view" }
  /** Set or clear (`multiplier` absent) one account's capacity multiplier. Answers `routing_view`. */
  | { req: "set_routing_multiplier"; account: string; multiplier?: number }
  | { req: "get_account_usage" }
  | { req: "get_usage_stats"; query: UsageStatsQuery }
  /** `wav` is base64 mono PCM16, at most 10 MiB decoded; needs `transcribe_v1`. */
  | { req: "transcribe_audio"; wav: string; language?: string }
  | { req: "transcribe_stream"; stream_id: number; op: "start" | "poll" | "finish" | "cancel" }
  | { req: "transcribe_stream"; stream_id: number; op: "push"; pcm: string }
  /** Needs a dedicated connection with no attached session. */
  | { req: "desktop_state_get"; space: string }
  | { req: "desktop_state_watch_activity"; session_ids: string[] }
  | { req: "desktop_state_subscribe"; space: string }
  | { req: "desktop_state_put"; space: string; device: string; expected_rev: number; changes: DesktopStateChange[] }
  | { req: "set_reasoning_effort"; session_id: string; effort: string }
  | { req: "set_speed_mode"; session_id: string; speed_mode: SpeedMode }
  | { req: "compact"; session_id: string }
  | { req: "rename_session"; session_id: string; title?: string }
  | { req: "set_session_env"; session_id: string; env: Record<string, string> }
  | { req: "set_agent_name"; session_id: string; name: string }
  | { req: "send_agent_message"; session_id: string; to_session: string; message: string; tldr?: string; recipient_swarm?: boolean }
  | { req: "set_session_saved"; session_id: string; saved: boolean; label?: string }
  | { req: "set_spawn_grant"; session_id: string; target_session_id: string; grant: SpawnGrantEdit }
  | {
      req: "applet_action";
      session_id: string;
      instance: string;
      action: AppletAction;
      state?: Record<string, unknown>;
      source_key?: string;
    }
  | { req: "close_applet"; session_id: string; instance: string }
  | { req: "rewind_undo"; session_id: string }
  /** Without `client_ids`, clears the queue (replies `ok`). With them, replies `soft_interrupts_cancelled`. */
  | { req: "cancel_soft_interrupts"; session_id: string; client_ids?: string[] }
  /** Replies `background_tool_result` when the `background_tool_result` capability is advertised, else `ok`. */
  | { req: "background_tool"; session_id: string }
  /** Cross-session search over titles and transcripts. Replies `session_search`. */
  | { req: "search_sessions"; query: string; limit?: number }
  | { req: "ping" };

/** Markdown/PDF panel state, shared with the native runtime. */
export type SidePanelPageFormat = "markdown" | "pdf";
export type SidePanelPageSource = "managed" | "linked_file" | "ephemeral";
export interface SidePanelPage {
  id: string;
  title: string;
  file_path: string;
  format: SidePanelPageFormat;
  source: SidePanelPageSource;
  content: string;
  /** Base64 PDF bytes, separate from the human-readable Markdown fallback. */
  pdf_data?: string;
  updated_at_ms: number;
}
/** A user intent from an applet node (`jcode.applet/1`). */
export interface AppletAction {
  action: string;
  args?: unknown;
}

/** One mounted applet instance. `document` follows the `jcode.applet/1` schema. */
export interface AppletInstance {
  id: string;
  applet: string;
  placement: { kind: string; [key: string]: unknown };
  scope?: { kind: string; [key: string]: unknown };
  lifetime?: "ephemeral" | "session" | "persistent";
  document: {
    revision: number;
    title: string;
    view: { type: string; [key: string]: unknown };
    state?: Record<string, unknown>;
    assets?: unknown[];
  };
}

/** All agent-mounted applet instances for one session, in mount order. */
export interface AgentApplets {
  instances: AppletInstance[];
}

export interface SidePanelSnapshot {
  /** Monotonic explicit-focus intent. Absent on older servers. */
  focus_revision?: number;
  focused_page_id: string | null;
  /** Omitted by the runtime when empty. */
  pages?: SidePanelPage[];
}

export interface ContextMeter {
  state: "live" | "saved" | "draft" | "unavailable";
  occupied_tokens: number | null;
  source: "provider_reported" | "historical_report" | "compaction_estimate" | "local_estimate" | "unknown";
  measured_at_ms: number | null;
  route: string | null;
  model_window_tokens: number | null;
  effective_budget_tokens: number | null;
  session_cap_tokens: number | null;
  compaction_mode: string | null;
  compaction_threshold_tokens: number | null;
  idle_precompaction_tokens: number | null;
  /** Published threshold above which one request's input costs more. Not an occupancy cap. */
  long_context_pricing_above_input_tokens?: number;
}

/** Counts and one local estimate. Never names, descriptions or schemas. */
export interface ContextOnDemandTools {
  mcp_tools: number;
  other_tools: number;
  /** Local estimate of the size if all were loaded. Not part of any category or the occupancy. */
  estimated_tokens: number;
}

export type ContextBreakdownKind =
  | "system_prompt"
  | "builtin_tools"
  | "skills_modes"
  | "dynamic_tools"
  | "agents"
  | "conversation"
  /** The snapcompact checkpoint projected for the serving route, not the stored archive. */
  | "snapcompact"
  | "unattributed";

export interface ContextBreakdownCategory {
  kind: ContextBreakdownKind;
  /** null means unavailable, not empty. */
  tokens: number | null;
}

export type ConversationPart =
  | "tool_results"
  | "reasoning"
  | "tool_calls"
  | "assistant_text"
  | "user_messages"
  | "reminders"
  | "images"
  | "provider_native";

export interface ContextConversationTool {
  /** Tool name only; never arguments or result content. */
  name: string;
  tokens: number;
}

export interface ContextConversationPart {
  kind: ConversationPart;
  tokens: number;
  /** Top tools by tokens, on the tool-results part only. */
  tools?: ContextConversationTool[];
}

export interface ContextConversationBreakdown {
  total_tokens?: number;
  parts: ContextConversationPart[];
}

export type ContextActionSavings =
  | { kind: "no_change" }
  | { kind: "estimate"; tokens: number }
  | { kind: "upper_bound"; tokens: number };

export type ContextActionStatus =
  | "no_eligible"
  | "unsupported"
  | "busy"
  | "savings_unknown"
  | "unknown";

export interface ContextActionForecast {
  current_tokens: number | null;
  compact: ContextActionSavings | null;
  shake: ContextActionSavings | null;
  /** Dry-run of the local archive, excluding provider-generated decisions. */
  compact_measurement?: ContextActionMeasurement;
  compact_status?: ContextActionStatus;
  shake_status?: ContextActionStatus;
}

export interface ContextActionMeasurement {
  before_tokens: number;
  after_tokens: number;
}

export type ShakeToolsAction =
  | { kind: "preview" }
  | { kind: "apply"; confirmation: string };

export interface ShakeToolsStats {
  outputs_elided: number;
  estimated_tokens_saved: number;
}

export type ShakeToolsResult =
  | { kind: "no_change" }
  | { kind: "preview"; confirmation: string; cache_at_risk: boolean; stats: ShakeToolsStats }
  | { kind: "applied"; stats: ShakeToolsStats; measurement?: ContextActionMeasurement };

export type ApiEvent =
  | { ev: "draft_models"; current: string | null; routes: ModelRouteInfo[] }
  | { ev: "draft_skills"; skills: unknown[] }
  | { ev: "hello_ok"; version: number; server: string; capabilities?: string[]; runtime_identity?: { pid: number; binary_path: string; git_hash: string; version_label?: string; reload_id?: string; generation: number } }
  | { ev: "ok" }
  | { ev: "runtime_command_result"; session_id: string; command: RuntimeCommand; data: unknown; message: string }
  | { ev: "error"; code: ErrorCode; message: string }
  | { ev: "project_directories"; directory: string; directories: string[] }
  | { ev: "sessions"; sessions: SessionInfo[]; workers?: Record<string, WorkerMeta> }
  | { ev: "swarm_status"; session_id: string; updated_at_unix_ms: number; members: SwarmMemberInfo[] }
  | ({ ev: "federated_roster" } & RosterSnapshot)
  | { ev: "attached"; session: SessionInfo; pending_ask_ids?: string[] }
  | { ev: "session_forked"; session: SessionInfo }
  | { ev: "session_closed"; session_id: string; dropped_queued_prompts: number }
  | { ev: "side_question_forked"; topic: SideQuestionTopic }
  | { ev: "side_questions"; topics: SideQuestionTopic[] }
  | { ev: "history"; session_id: string; messages: HistoryMessage[]; images?: RenderedImage[] }
  | { ev: "memory_injected"; session_id: string; count: number; content: string; memory?: MemoryDisplay }
  | { ev: "memory_activity"; session_id: string; activity: MemoryActivitySnapshot }
  | ({ ev: "skill_advice"; session_id: string } & SkillAdvice)
  | { ev: "compacted_history"; session_id: string; messages: HistoryMessage[]; images?: RenderedImage[]; compacted_total: number; compacted_visible: number; compacted_remaining: number; compacted_hidden_prompts?: number }
  | { ev: "history_page"; session_id: string; fragments: HistoryFragment[]; before: string | null }
  | { ev: "history_image_chunk"; session_id: string; key: string; offset: number; total: number; data: string }
  | { ev: "pong" }
  | { ev: "text_delta"; session_id: string; text: string; message_id?: string }
  | { ev: "text_done"; session_id: string; message_id?: string }
  | { ev: "text_replace"; session_id: string; message_id?: string; text: string }
  | { ev: "reasoning_delta"; session_id: string; text: string }
  | { ev: "reasoning_done"; session_id: string; duration_secs?: number }
  | { ev: "tool_start"; session_id: string; call_id: string; name: string }
  | { ev: "tool_input_delta"; session_id: string; call_id: string; delta: string }
  | { ev: "tool_exec"; session_id: string; call_id: string; name: string }
  | {
      ev: "tool_receipts";
      session_id: string;
      call_id: string;
      codemode_status: CodemodeStatus;
      /** Inner calls so far; unfinished ones are `running`. */
      codemode_calls?: CodemodeCall[];
      codemode_calls_omitted?: number;
      report_body_bytes?: number;
    }
  | { ev: "queued_prompts"; session_id: string; prompts: QueuedPrompt[] }
  | { ev: "rollout_admission"; session_id: string; hold: RolloutAdmissionHold | null }
  | { ev: "queued_prompt_removed"; session_id: string; prompt_id: string; outcome: QueuedPromptRemovalOutcome }
  | { ev: "queued_prompt_edited"; session_id: string; prompt_id: string; outcome: QueuedPromptEditOutcome }
  | { ev: "prompt_previews"; session_id: string; total: number; previews: PromptPreview[] }
  | { ev: "session_images"; session_id: string; images: unknown[] }
  | { ev: "session_image"; session_id: string; image_id: string; media_type: string; offset: number; total: number; data: string }
  | {
      ev: "context_breakdown";
      session_id: string | null;
      model: string | null;
      total_tokens: number | null;
      limit_tokens: number | null;
      estimated: boolean;
      categories: ContextBreakdownCategory[];
      action_forecast?: ContextActionForecast;
      meter?: ContextMeter;
      /** Occupancy minus estimated categories. A signed discrepancy, not a category. */
      residual_tokens?: number;
      /** Tool definitions reachable on demand but not in the request now. Counts only. Absent means unknown. */
      on_demand_tools?: ContextOnDemandTools;
      /** Sub-rows of the Conversation category; absent on older payloads. */
      conversation?: ContextConversationBreakdown;
    }
  | { ev: "shake_tools"; session_id: string; result: ShakeToolsResult }
  | { ev: "user_image_ids"; session_id: string; original_content: string; content: string; image_ids: string[]; image_ordinals?: number[] }
  | { ev: "usage_limit"; session_id: string; provider: string; model: string; account: string | null; window: string; reset: string; action: string; target: string | null; message: string }
  | { ev: "tool_output_delta"; session_id: string; call_id: string; delta: string }
  | { ev: "project_mcp"; session_id: string; catalog: ProjectMcpCatalog }
  | { ev: "tools"; session_id: string; tools: SessionToolDefinition[] }
  | { ev: "tool_call"; session_id: string; call_id: string; name: string; input: unknown }
  | {
      ev: "tool_done";
      session_id: string;
      call_id: string;
      name: string;
      output: string;
      error?: string;
      codemode_status?: CodemodeStatus;
      /** Dispatched calls only. This does not replace the wrapper output. */
      codemode_calls?: CodemodeCall[];
      codemode_calls_omitted?: number;
      report_body_bytes?: number;
      /** The typed answer when this is a completed `ask`. */
      ask?: AskRecord;
      /** What a completed `memory` call read or wrote, as entries. */
      memory?: MemoryDisplay;
    }
  | {
      /** Estimated provider context charge of both sides of a completed tool call. */
      ev: "tool_token_usage";
      session_id: string;
      call_id: string;
      argument_tokens: number;
      result_tokens: number;
    }
  | { ev: "side_panel_state"; session_id: string; snapshot: SidePanelSnapshot }
  | { ev: "applet_state"; session_id: string; snapshot: AgentApplets }
  | { ev: "side_pane_images"; session_id: string; images: RenderedImage[] }
  /** Latest provider request snapshot. Replace previous counts rather than summing events. */
  | {
      ev: "token_usage";
      session_id: string;
      input: number;
      output: number;
      /** Full prompt including cache hits and writes, when normalized by the daemon. */
      prompt_tokens?: number;
      cache_read_input?: number;
      cache_creation_input?: number;
      cache_write_ttls?: CacheWriteTtls;
      /** Replaces the previous response's estimate. Absence is unknown, not free. */
      pricing?: UsagePricingStatus;
      effective_budget?: number;
    }
  | {
      /** Final counters for one completed provider request. Not replayed with history. */
      ev: "request_usage";
      session_id: string;
      request_id: string;
      provider: string;
      model: string;
      input: number | null;
      output: number | null;
      cache_read_input?: number;
      cache_creation_input?: number;
    }
  | { ev: "context_cap_changed"; session_id: string; max_context_tokens: number | null; effective_budget: number }
  | { ev: "compaction_threshold_changed"; session_id: string; threshold_tokens: number | null; effective_threshold: number | null }
  /** The routing policy chose the account for the session's next turn. `pending` is the account a warm session moves to at its next cache-cold seam. */
  | { ev: "routing_decision"; session_id: string; account: string; reason: string; warnings?: string[]; pending?: string }
  /** The turn is held on a spending limit. An update to the same gate with `wait` confirms Wait. */
  | { ev: "routing_gate"; session_id: string; gate_id: string; reason: string; options: RoutingGateOption[]; limit?: RoutingGateLimit; wait?: RoutingGateWait }
  /** A gate was answered or abandoned. Close the matching card. */
  | { ev: "routing_gate_closed"; session_id: string; gate_id: string }
  /** Text answer to `routing_intent`. */
  | { ev: "routing_status"; text: string }
  | { ev: "route_pin_status"; pin: RoutingRoutePin | null }
  | { ev: "routing_view"; view: RoutingView }
  | { ev: "account_usage"; anthropic: AccountUsageSnapshot[]; openai: AccountUsageSnapshot[]; providers?: RemoteProviderUsage[] }
  | { ev: "usage_stats"; stats: UsageStats }
  | { ev: "directory_entries"; session_id: string; entries: DirectoryEntry[]; truncated: boolean }
  | { ev: "file_references"; session_id: string; resolutions: FileReferenceResolution[] }
  | { ev: "file_reference_opened"; session_id: string; preview: FileReferencePreview }
  | { ev: "audio_transcript"; text: string }
  | { ev: "transcript_stream"; stream_id: number; finished: boolean; text?: string }
  | { ev: "desktop_state_activity"; revision: number; active: string[] }
  | { ev: "desktop_state"; space: string; rev: number; entries: DesktopStateEntry[] }
  | { ev: "desktop_state_applied"; space: string; rev: number; entries: DesktopStateEntry[] }
  | { ev: "desktop_state_conflict"; space: string; rev: number; full: boolean; entries: DesktopStateEntry[] }
  | { ev: "desktop_state_rejected"; reason: DesktopStateRejection; message: string }
  | { ev: "desktop_state_changed"; space: string; rev: number; device: string; entries: DesktopStateEntry[] }
  /** Persisted prompt occupancy replayed on attach, so a context meter is filled before the next turn reports usage. Not a turn's usage: no cost or turn stats. */
  | { ev: "context_occupancy"; session_id: string; prompt_tokens: number }
  /** Cumulative keepalive-only usage. Not a turn or transcript event. */
  | { ev: "cache_keepalive"; session_id: string; usage: CacheKeepaliveUsage }
  | {
      ev: "kv_cache_miss";
      session_id: string;
      reason: string;
      harness_caused: boolean;
      missed_tokens: number;
      expected_tokens: number;
      read_tokens: number;
      documented_cause?: string;
      message: string;
    }
  | { ev: "turn_stopped"; session_id: string; reason: TurnStopReason; message: string; provider_stop_reason?: string }
  | { ev: "provider_guardrail_retry"; session_id: string; turn_id: string; attempt: number; max_attempts: number }
  | { ev: "peer_user_message"; session_id: string; content: string }
  | { ev: "agent_message"; session_id: string; from_session: string; from_name: string | null; message: string }
  | { ev: "agent_message_sent"; session_id: string; queued: boolean }
  /** A swarm worker posted a notice for the coordinator's session. */
  | { ev: "swarm_worker_notice"; session_id: string; message: string }
  /** `pending_soft_interrupts`: queued messages this turn never saw (only when nonzero). */
  | { ev: "turn_done"; session_id: string; success?: boolean; stop_reason?: TurnStopReason; pending_soft_interrupts?: number }
  /**
   * Queued soft interrupts reached the model. Output after this event was written
   * having seen them. Several queued messages arrive as one user message, so
   * `client_ids` lists every id delivered, in queue order. `point` is B, C, D, or
   * `turn_start` (sent while idle, so it started a turn).
   */
  | {
      ev: "soft_interrupt_injected";
      author?: MessageAuthor;
      session_id: string;
      /** Delivered human input, or a prompt from the agent or automation in `author`. Use client_ids, not text, to identify local pickups. */
      content?: string;
      /** UTC Unix milliseconds of the stored message. Older daemons omit it. */
      timestamp_ms?: number;
      client_ids: string[];
      point: string;
      tools_skipped?: number;
      display_role?: string;
    }
  /** Reply to a filtered `cancel_soft_interrupts`. Decided atomically against delivery. */
  | { ev: "soft_interrupts_cancelled"; cancelled: string[]; not_queued: string[] }
  /** Reply to `background_tool`. */
  | { ev: "background_tool_result"; moved: boolean; tool_call_id?: string; tool_name?: string }
  | { ev: "focus_requested"; session_id: string; from_session?: string; from_name?: string }
  | {
      ev: "wake_requested";
      session_id: string;
      reason: string;
      notification: string;
    }
  | {
      ev: "background_progress";
      session_id: string;
      task_id: string;
      label: string;
      percent?: number;
      summary: string;
      detail?: string;
      done?: boolean;
    }
  | { ev: "background_tasks"; session_id: string; snapshot: { tasks: BackgroundTaskSummary[]; output?: BackgroundTaskOutput } }
  | { ev: "message_accepted"; session_id: string }
  | {
      ev: "ask_request";
      session_id: string;
      request_id: string;
      tool_call_id: string;
      requester_label?: string;
      questions: AskQuestion[];
      /** Replace the card for the same request ID when this increases. */
      revision?: number;
      /** Read-only native applet node. */
      body?: { type: string; [key: string]: unknown };
      /** Who may answer; omitted means a plain question. */
      kind?: "mcp_approval" | "worker_mcp_approval" | "premium_spawn" | "cold_wake" | "computer_use";
      /** Set when an attached client opened the ask, not the session's agent. */
      opened_by?: AskOpener;
    }
  | { ev: "client_ask_state"; session_id: string; request_id: string; revision: number; created: boolean }
  | { ev: "client_asks"; session_id: string; open: OpenClientAsk[]; resolved: AskRecord[] }
  | {
      ev: "client_ask_resolved";
      session_id: string;
      request_id: string;
      opened_by: AskOpener;
      resolution: ClientAskResolution;
    }
  | { ev: "ask_settled"; session_id: string; tool_call_id: string; record: AskRecord }
  | { ev: "ask_closed"; session_id: string; request_id: string; closure: AskClosure }
  | { ev: "mobile_session_close_requested"; session_id: string; expires_at_ms: number }
  | {
      ev: "permission_request";
      session_id: string;
      request_id: string;
      tool_name: string;
      description: string;
    }
  /** Attachment recovery intent. Can precede attached. Never auto-sent by the bridge. */
  | { ev: "session_recovery"; session_id: string; continuation_message: string; reconnect_notice?: string }
  | { ev: "session_status"; session_id: string; status: string; pending_soft_interrupts?: number }
  | { ev: "mcp_ready"; session_id: string; tool_count: number; failed_servers: string[] }
  | { ev: "connection_phase"; session_id: string; phase: string }
  | {
      ev: "model_info";
      session_id: string;
      provider?: string;
      model?: string;
      reasoning_effort?: string;
      auth_method?: string;
      /** OAuth account the daemon's account router selected. */
      account_label?: string;
      /** Masked email of the OAuth account serving the session. */
      account_masked_email?: string;
    }
  /**
   * Where a model switch stands. A switch asked for mid-turn is answered with
   * `queued` and applies once the turn ends. `model_info` keeps the model the
   * session actually runs until `applied` follows.
   */
  | {
      ev: "model_switch";
      session_id: string;
      state: "queued" | "applied" | "cancelled" | "failed";
      model?: string;
      error?: string;
    }
  | { ev: "models"; session_id: string; models: string[]; current?: string }
  | {
      ev: "runtime_info";
      session_id: string;
      provider?: string;
      model?: string;
      reasoning_effort?: string;
      auth_method?: string;
      /** OAuth account the daemon's account router selected. */
      account_label?: string;
      /** Masked email of the OAuth account serving the session. */
      account_masked_email?: string;
      routes: ModelRouteInfo[];
      speed_mode?: SpeedMode;
      speed_options?: SpeedOption[];
    }
  | { ev: "speed_mode_changed"; session_id: string; speed_mode: SpeedMode; speed_options: SpeedOption[] }
  | { ev: "speed_mode_reported"; session_id: string; requested: SpeedMode | null; actual: SpeedMode }
  | { ev: "provider_status_detail"; session_id: string; detail: string }
  | {
      ev: "persistent_turn";
      session_id: string;
      state:
        | { mode: "persistent"; started_at: string; deadline: string }
        | { mode: "fell_back_to_max" };
    }
  | { ev: "credential_updated"; provider: string; configured: boolean }
  | {
      ev: "file_content";
      session_id: string;
      path: string;
      content: string;
      size: number;
      truncated: boolean;
    }
  | { ev: "session_git_head"; session_id: string; branch: string | null; head: string }
  | { ev: "session_git"; session_id: string; result: SessionGitResult }
  | { ev: "files"; session_id: string; paths: string[] }
  | { ev: "text_matches"; session_id: string; matches: TextMatch[] }
  | {
      ev: "file_status";
      session_id: string;
      path: string;
      exists: boolean;
      kind: string;
      size?: number;
      modified_ms?: number;
    }
  | { ev: "todo_state"; session_id: string; state: TodoSnapshot }
  | {
      ev: "session_search";
      query: string;
      titles: SessionSearchHit[];
      messages: SessionSearchHit[];
      indexed_sessions: number;
      truncated?: boolean;
    }
  | { ev: "compacted"; session_id: string; message: string }
  | {
      ev: "compaction_divider";
      session_id: string;
      /** Divider body: the label, then the expandable detail after a blank line. */
      content: string;
      /** The compaction is still summarizing: show the running divider. */
      running?: boolean;
      /** summary | snapcompact | native | drop */
      method?: string;
      /** Trigger label, e.g. reactive or idle_precompact. */
      trigger?: string;
      pre_tokens?: number;
      post_tokens?: number;
    }
  | {
      ev: "session_renamed";
      session_id: string;
      title?: string;
      display_title: string;
    };

/**
 * An event kind this SDK does not know about.
 *
 * The harness may add events at any time within protocol v1, so one can arrive
 * at runtime. It is deliberately *not* part of `ApiEvent`: a member with
 * `ev: string` widens the discriminant, and TypeScript then refuses to narrow
 * `event.ev === "text_delta"` to the text-delta member, leaving every field
 * typed `unknown`. Forward compatibility is a runtime property, and paying for
 * it with the type safety of the ninety-nine percent case is a bad trade.
 *
 * Handle these with a `default` branch, or filter with `isKnownEvent`.
 */
export interface UnknownApiEvent {
  ev: string;
  [key: string]: unknown;
}

/** Any frame off the wire, known or not. Narrow with `isKnownEvent`. */
export type AnyApiEvent = ApiEvent | UnknownApiEvent;

export type ApiEventKind = ApiEvent["ev"];

export interface ClientFrame {
  v: number;
  id: number;
  [key: string]: unknown;
}

export type ServerFrame = { v: number; reply_to?: number } & UnknownApiEvent;

/** Every event tag the SDK knows about, for drift checks and routing. */
export const KNOWN_EVENT_KINDS = [
  "runtime_command_result",
  "draft_models",
  "draft_skills",
  "hello_ok",
  "ok",
  "error",
  "project_directories",
  "sessions",
  "swarm_status",
  "federated_roster",
  "attached",
  "session_forked",
  "session_closed",
  "side_question_forked",
  "side_questions",
  "history",
  "compacted_history",
  "history_page",
  "history_image_chunk",
  "queued_prompts",
  "rollout_admission",
  "queued_prompt_removed",
  "queued_prompt_edited",
  "prompt_previews",
  "session_images",
  "session_image",
  "context_breakdown",
  "shake_tools",
  "user_image_ids",
  "usage_limit",
  "side_pane_images",
  "side_panel_state",
  "applet_state",
  "pong",
  "text_delta",
  "text_done",
  "text_replace",
  "reasoning_delta",
  "reasoning_done",
  "tool_start",
  "tools",
  "tool_call",
  "tool_input_delta",
  "tool_exec",
  "tool_receipts",
  "tool_done",
  "tool_token_usage",
  "tool_output_delta",
  "token_usage",
  "request_usage",
  "context_cap_changed",
  "compaction_threshold_changed",
  "routing_decision",
  "routing_gate",
  "routing_gate_closed",
  "routing_status",
  "route_pin_status",
  "routing_view",
  "account_usage",
  "usage_stats",
  "directory_entries",
  "audio_transcript",
  "transcript_stream",
  "desktop_state",
  "desktop_state_applied",
  "desktop_state_conflict",
  "desktop_state_rejected",
  "desktop_state_activity",
  "desktop_state_changed",
  "context_occupancy",
  "cache_keepalive",
  "kv_cache_miss",
  "memory_injected",
  "memory_activity",
  "skill_advice",
  "peer_user_message",
  "agent_message",
  "agent_message_sent",
  "swarm_worker_notice",
  "turn_done",
  "provider_guardrail_retry",
  "soft_interrupt_injected",
  "soft_interrupts_cancelled",
  "background_tool_result",
  "turn_stopped",
  "wake_requested",
  "focus_requested",
  "background_progress",
  "background_tasks",
  "message_accepted",
  "ask_request",
  "client_ask_state",
  "client_asks",
  "client_ask_resolved",
  "ask_settled",
  "ask_closed",
  "mobile_session_close_requested",
  "permission_request",
  "session_status",
  "session_recovery",
  "mcp_ready",
  "connection_phase",
  "model_info",
  "model_switch",
  "models",
  "runtime_info",
  "speed_mode_changed",
  "speed_mode_reported",
  "provider_status_detail",
  "persistent_turn",
  "credential_updated",
  "project_mcp",
  "session_git_head",
  "session_git",
  "file_content",
  "file_references",
  "file_reference_opened",
  "files",
  "text_matches",
  "file_status",
  "todo_state",
  "session_search",
  "compacted",
  "compaction_divider",
  "session_renamed",
] as const;

/** Every request tag the SDK can send. */
export const KNOWN_REQUEST_KINDS = [
  "runtime_command",
  "hello",
  "list_draft_models",
  "list_draft_skills",
  "watch_background_tasks",
  "cancel_background_task",
  "list_project_directories",
  "list_sessions",
  "resolve_sessions",
  "archive_session",
  "restore_session",
  "set_retention_policy",
  "create_session",
  "attach_session",
  "fork_session",
  "fork_side_question",
  "list_side_questions",
  "get_side_question_history",
  "promote_side_question",
  "transfer_session",
  "detach_session",
  "close_session",
  "configure_tools",
  "list_tools",
  "tool_result",
  "send_message",
  "send_skill_message",
  "cancel",
  "retry_egress",
  "force_stop_turn",
  "soft_interrupt",
  "queue_prompt",
  "edit_queued_prompt",
  "set_queued_prompt_editing",
  "set_queued_prompt_mode",
  "interrupt_queued_prompt",
  "interrupt_queued_prompts",
  "cancel_rollout",
  "get_queued_prompts",
  "remove_queued_prompt",
  "reorder_queued_prompts",
  "get_prompt_previews",
  "list_session_images",
  "get_session_image",
  "session_context_breakdown",
  "session_shake_tools",
  "get_history",
  "get_compacted_history",
  "get_history_page",
  "get_history_image_chunk",
  "peek_session",
  "clear",
  "rewind",
  "rewind_transcript",
  "ask_response",
  "reply_with_attachments",
  "open_client_ask",
  "update_client_ask",
  "withdraw_client_ask",
  "list_client_asks",
  "permission_response",
  "list_models",
  "get_runtime_info",
  "set_api_key",
  "clear_api_key",
  "notify_auth_changed",
  "invalidate_usage",
  "project_mcp",
  "session_git_head",
  "session_git",
  "replace_session_file",
  "read_file",
  "resolve_file_references",
  "open_file_reference",
  "find_files",
  "list_directory",
  "search_text",
  "file_status",
  "get_todo_state",
  "ack_todo_follow_up",
  "set_model",
  "cancel_pending_model",
  "set_context_cap",
  "set_compaction_threshold",
  "routing_gate_answer",
  "routing_intent",
  "get_routing_view",
  "set_routing_multiplier",
  "get_account_usage",
  "get_usage_stats",
  "transcribe_audio",
  "transcribe_stream",
  "desktop_state_get",
  "desktop_state_subscribe",
  "desktop_state_watch_activity",
  "desktop_state_put",
  "set_reasoning_effort",
  "set_speed_mode",
  "compact",
  "rename_session",
  "set_session_env",
  "set_agent_name",
  "send_agent_message",
  "set_session_saved",
  "set_spawn_grant",
  "applet_action",
  "close_applet",
  "rewind_undo",
  "cancel_soft_interrupts",
  "background_tool",
  "search_sessions",
  "ping",
] as const;

export function isKnownEvent(frame: AnyApiEvent): frame is ApiEvent {
  return (KNOWN_EVENT_KINDS as readonly string[]).includes(frame.ev);
}

/** Natural completion has no stop reason. Transport loss is not proof of a crash. */
export type TurnStopReason = "interrupted" | "failure" | "crash" | "provider_guardrail" | "limit_reached" | "unknown";

/** `ask` tool question. */
export interface AskQuestion {
  question: string;
  header?: string;
  options: { label: string; description?: string }[];
  multi_select?: boolean;
  allow_other?: boolean;
  approval?: ToolApproval;
}

export type ApprovalChoice = "deny" | "allow_once" | "always_allow_tool" | "always_allow_server" | "allow_for_session" | "not_now";

export interface ToolApproval {
  server: string;
  tool: string;
  arguments: unknown;
  worker?: string;
  choices: ApprovalChoice[];
}

export type AskClosure =
  | { outcome: "answered"; by: string }
  | { outcome: "withdrawn"; reason: string };

export interface AskAnswer {
  selected: string[];
  other?: string;
  comments?: Record<string, string>;
  /** Images as [media type, base64], matching QueuePrompt. */
  other_images?: [string, string][];
  comment_images?: Record<string, [string, string][]>;
}

export type AskFieldValue = string | string[] | number | boolean;

/** Both answer properties absent means the user declined. */
export interface AskResponse {
  /** Revision shown on the card, if supplied by the daemon. */
  revision?: number;
  answers?: AskAnswer[];
  /** One value per native widget, keyed by its bind ID. An empty object submits. */
  fields?: Record<string, AskFieldValue>;
}

/** One answered `ask` call: the questions as asked and the reply. Image payloads are not kept. */
export interface AskRecord {
  questions: AskQuestion[];
  response: AskResponse;
  withdrawal_reason?: string;
  /** Set when an attached client, not the agent, opened the ask. */
  opened_by?: AskOpener;
  /** Where the person answered, e.g. "Jcode Desktop on the host machine". */
  answered_by?: string;
}

/** The attached client that opened an ask: its display name and its own key. */
export interface AskOpener {
  client: string;
  key: string;
}

/** A native card body: exactly one of an applet view tree or Express source. */
export interface AskBody {
  view?: { type: string; [key: string]: unknown };
  express?: string;
}

export interface OpenClientAsk {
  request_id: string;
  opened_by: AskOpener;
  revision: number;
  questions: AskQuestion[];
}

export type ClientAskResolution =
  | { outcome: "answered"; record: AskRecord }
  | { outcome: "withdrawn"; reason: string }
  | { outcome: "session_gone" };
