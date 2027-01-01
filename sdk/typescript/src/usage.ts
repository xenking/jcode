import type { CacheWriteTtls, HistoryMessage, ServerFrame, UsagePricingStatus } from "./protocol.js";

function isCounter(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
}

function validTtls(value: unknown): value is CacheWriteTtls {
  return typeof value === "object" && value !== null
    && "five_minutes" in value && isCounter(value.five_minutes)
    && "one_hour" in value && isCounter(value.one_hour);
}

function validNanos(value: unknown): value is string {
  // JSON.parse may have rounded a numeric receipt. Only decimal u64 strings
  // are lossless, and bounding the length keeps BigInt parsing bounded too.
  return typeof value === "string" && /^(0|[1-9][0-9]{0,19})$/.test(value)
    && BigInt(value) <= 0xffff_ffff_ffff_ffffn;
}

function validPricing(value: unknown): value is UsagePricingStatus {
  if (!value || typeof value !== "object" || !("status" in value)) return false;
  if (value.status === "unpriced" || value.status === "partial") return true;
  return value.status === "metered" && "nanos" in value && validNanos(value.nanos);
}

/** Legacy byte-bounded fragments contain daemon JSON instead of public
 * ResponseStats. A legacy numeric receipt is recoverable only while safe. */
export function normalizePagedUsage(message: HistoryMessage): void {
  const stats = message?.response_stats;
  if (!stats || typeof stats !== "object") return;
  if ("turn_prompt_tokens" in stats) {
    if (isCounter(stats.turn_prompt_tokens)) stats.prompt_tokens = stats.turn_prompt_tokens;
    else delete stats.prompt_tokens;
    delete stats.turn_prompt_tokens;
  } else if (!("prompt_scope" in stats) || stats.prompt_scope !== "turn") {
    // Unmarked daemon rows report only the last context, including unpriced rows.
    delete stats.prompt_tokens;
  }
  if ("prompt_scope" in stats) delete stats.prompt_scope;
  const nanos: unknown = stats.metered_cost_nanos;
  if (isCounter(nanos)) stats.metered_cost_nanos = String(nanos);
  else if (!validNanos(nanos)) delete stats.metered_cost_nanos;
}

/** Historical estimates are already complete-turn sums, never stream deltas. */
export function normalizeHistoryUsage(frame: ServerFrame): void {
  if (!Array.isArray(frame.messages)) return;
  for (const message of frame.messages) {
    const stats = message?.response_stats;
    if (!stats || typeof stats !== "object") continue;
    const complete = isCounter(stats.input_tokens) && isCounter(stats.output_tokens);
    if (!complete || !isCounter(stats.prompt_tokens)) delete stats.prompt_tokens;
    if (!complete || !validNanos(stats.metered_cost_nanos)) delete stats.metered_cost_nanos;
  }
}

/** Normalize untyped transport input once, before listeners and run() see it. */
export function normalizeTokenUsage(frame: ServerFrame): void {
  let partial = false;
  for (const key of ["input", "output"]) {
    if (!(key in frame)) frame[key] = frame[`${key}_tokens`];
    if (isCounter(frame[key])) continue;
    // Protocol v1 requires numeric input and output even for partial snapshots.
    frame[key] = 0;
    partial = true;
  }
  for (const key of ["prompt_tokens", "cache_read_input", "cache_creation_input"]) {
    if (frame[key] === undefined || isCounter(frame[key])) continue;
    if (frame[key] !== null) partial = true;
    delete frame[key];
  }
  const split = frame.cache_write_ttls;
  if (split !== undefined && !validTtls(split)) {
    if (split !== null) partial = true;
    delete frame.cache_write_ttls;
  }
  if (partial || (frame.pricing != null && !validPricing(frame.pricing))) {
    frame.pricing = { status: "partial" };
  } else if (frame.pricing === null) {
    delete frame.pricing;
  }
}
