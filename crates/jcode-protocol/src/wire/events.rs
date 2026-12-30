//! Events emitted by the daemon wire protocol.

use super::*;

#[rustfmt::skip] // Keep compact legacy variants in the wire enum's size budget.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[expect(
    clippy::large_enum_variant,
    reason = "wire protocol prioritizes straightforward serde payloads over boxing every larger event variant"
)]
pub enum ServerEvent {
    /// Authoritative attachment boundary, sent before the corresponding History.
    #[serde(rename = "turn_state")]
    TurnState {
        session_id: String,
        runtime_generation: String,
        turn_id: Option<u64>,
        latest_turn_id: u64,
    },
    /// Published before any output from an accepted server turn.
    #[serde(rename = "turn_started")]
    TurnStarted { identity: TurnIdentity },
    /// All events owned by a turn, including its terminal, share this scope.
    #[serde(rename = "turn_event")]
    TurnEvent {
        identity: TurnIdentity,
        event: Box<ServerEvent>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text_frames: Option<Vec<jcode_session_types::assistant_text::AssistantTextFrame>>,
    },
    /// Serialized todo card snapshot containing todos, plan, and goals.
    #[serde(rename = "todos")]
    Todos {
        session_id: String,
        payload: String,
        /// True when this daemon sends a fresh snapshot whenever the stored
        /// todo state changes, so the client need not poll. Absent on older
        /// daemons, which only answer `get_todos`.
        #[serde(default, skip_serializing_if = "is_false")]
        pushes: bool,
    },
    UsageStats {
        id: u64,
        stats: jcode_usage_types::UsageStats,
    },
    #[serde(rename = "account_usage")]
    AccountUsage {
        id: u64,
        anthropic: Vec<AccountUsageSnapshot>,
        openai: Vec<AccountUsageSnapshot>,
    },
    #[serde(rename = "provider_usage")]
    ProviderUsage {
        id: u64,
        providers: Vec<jcode_usage_types::RemoteProviderUsage>,
    },
    #[serde(rename = "runtime_command_result")]
    RuntimeCommandResult {
        id: u64,
        command: String,
        data: serde_json::Value,
        message: String,
    },
    #[serde(rename = "background_tasks")]
    BackgroundTasks {
        id: u64,
        #[serde(flatten)]
        snapshot: jcode_background_types::BackgroundTasksSnapshot,
    },
    #[serde(rename = "tools")]
    Tools {
        id: u64,
        tools: Vec<SessionToolDefinition>,
    },
    ToolCall {
        session_id: String,
        call_id: String,
        name: String,
        input: serde_json::Value,
    },
    /// An autonomous wake was requested. In external wake mode this event is
    /// emitted instead of starting or injecting into a turn.
    WakeRequested {
        session_id: String,
        reason: String,
        notification: String,
    },
    /// Another session asked the user-facing client attached to this session to
    /// raise it (select the tab, bring the window forward). Best effort.
    FocusRequested {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from_session: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from_name: Option<String>,
    },
    /// Acknowledgment of request
    Ack { id: u64 },
    /// Authoritative worker routing after a successful session preference update.
    AgentModelsChanged {
        id: u64,
        session_id: String,
        #[serde(default)]
        overrides: std::collections::BTreeMap<String, String>,
    },
    /// Streaming text delta
    TextDelta { text: String },
    /// Assistant text message boundary within a provider response.
    TextDone,

    /// Raw reasoning text for live client styling. Recorded in history even
    /// when older clients ignore this event.
    #[serde(rename = "reasoning_delta")]
    ReasoningDelta { text: String },
    /// Close the live reasoning region before normal text or a tool call.
    #[serde(rename = "reasoning_done")]
    ReasoningDone {
        /// Wall-clock reasoning duration in seconds, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_secs: Option<f64>,
    },
    /// Replace the current turn's streamed text content, for example when a
    /// provider retry rolls back a partial response.
    TextReplace { text: String },
    /// Source-aware correction of a completed provider message. Unlike the
    /// legacy response-wide replacement, preserve everything before an exact
    /// trailing old_text match (including already committed messages).
    TextSuffixReplace { old_text: String, new_text: String },
    /// Tool call started
    ToolStart { id: String, name: String },
    /// Tool input delta (streaming JSON)
    ToolInput {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        delta: String,
    },
    /// Tool call ended, now executing
    ToolExec { id: String, name: String },
    /// Tool execution completed
    ToolDone {
        id: String,
        name: String,
        output: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(default, flatten, skip_serializing_if = "Option::is_none")]
        codemode: Option<Box<jcode_session_types::CodemodeSummary>>,
        /// The typed answer when this is a completed `ask`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ask: Option<Box<jcode_session_types::AskRecord>>,
        /// Display-only memory entries of a memory call or injection.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        memory: Option<Box<jcode_session_types::MemoryDisplay>>,
    },
    /// The tool call and result charges in the provider conversation estimate.
    #[serde(rename = "tool_token_usage")]
    ToolTokenUsage {
        call_id: String,
        argument_tokens: usize,
        result_tokens: usize,
    },
    /// Rendered images produced during the live turn, including image-bearing
    /// tool results and provider-native image generation. Lets remote clients
    /// render them inline immediately instead of waiting for History reload.
    SidePaneImages {
        session_id: String,
        images: Vec<jcode_session_types::RenderedImage>,
    },
    /// Image generated by a provider-native image generation tool.
    GeneratedImage {
        id: String,
        path: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        metadata_path: Option<String>,
        output_format: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        revised_prompt: Option<String>,
    },
    /// Batch tool progress update, including currently-running subcalls
    BatchProgress { progress: BatchProgress },
    /// Display-only snapshot of the inner calls a running `codemode` or
    /// `batch` call `id` has made so far. Unfinished calls are `running`.
    /// Keeps arriving after the call moved to the background.
    ToolReceipts {
        id: String,
        #[serde(flatten)]
        codemode: Box<jcode_session_types::CodemodeSummary>,
    },
    /// Token usage update
    #[serde(rename = "tokens")]
    TokenUsage {
        input: u64,
        output: u64,
        /// A remote loop supplied only its final response. Its counters and
        /// price describe that response, never the entire turn or session.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        response_only: bool,
        /// Full prompt including cache reads and writes exactly once, resolved
        /// while the request's transport (not just its display name) is known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt_tokens: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_read_input: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_creation_input: Option<u64>,
        /// Breakdown of `cache_creation_input`, never added to that total.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_write_ttls: Option<jcode_message_types::CacheWriteTtls>,
        /// Per-response coverage, never an increment to add on each frame.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pricing: Option<UsagePricingStatus>,
        /// Authoritative session context budget after applying its override.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effective_budget: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_tps_milli: Option<u64>,
    },

    /// Final counters for one completed provider request, not a stream snapshot.
    RequestUsage {
        session_id: String,
        request_id: String,
        provider: String,
        model: String,
        input: Option<u64>,
        output: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempt_timing: Option<jcode_session_types::AttemptTiming>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_read_input: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_creation_input: Option<u64>,
    },

    /// Prompt occupancy of the session's active context, replayed when a client
    /// attaches so a resumed client can paint its context meter before the next
    /// provider call reports usage.
    ///
    /// This is a persisted snapshot of a completed request, not a completed
    /// call of the current turn: it must never contribute to turn stats, cost,
    /// or the live activity projection.
    ///
    /// It names its session because it follows the attach history directly,
    /// before a bridging client has learned which session the connection is
    /// bound to from the correlated state reply.
    ContextOccupancy {
        session_id: String,
        prompt_tokens: u64,
    },

    /// Cumulative keepalive-only usage, sent live and on attach.
    CacheKeepalive {
        session_id: String,
        usage: jcode_message_types::CacheKeepaliveUsage,
    },

    /// Prompt-shape signature for the API request that will later report token
    /// usage. Remote clients use this to diagnose KV-cache misses.
    KvCacheRequest {
        system_static_hash: u64,
        tools_hash: u64,
        messages_hash: u64,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        message_hashes: Vec<u64>,
        message_count: usize,
        tool_count: usize,
        #[serde(default)]
        system_static_chars: usize,
        #[serde(default)]
        tools_json_chars: usize,
        #[serde(default)]
        messages_json_chars: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ephemeral_hash: Option<u64>,
        #[serde(default)]
        ephemeral_chars: usize,
        #[serde(default)]
        ephemeral_message_count: usize,
    },

    /// Daemon-classified KV (prompt) cache miss for the request that just
    /// completed. Emitted after `tokens`. `reason` is a stable snake_case id
    /// (e.g. `prefix_changed`, `tools_changed`, `expired`, `model_switch`).
    KvCacheMiss {
        reason: String,
        /// True when the harness itself changed the cached prefix.
        harness_caused: bool,
        /// Diagnostic shortfall, or current uncached input on a provider switch.
        missed_tokens: u64,
        /// Prior reusable input, or current input on a provider switch.
        expected_tokens: u64,
        read_tokens: u64,
        /// Documented intentional invalidation that explains the miss.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        documented_cause: Option<String>,
        /// Ready-to-display one-line summary.
        message: String,
    },

    /// Active transport/connection type for the current stream
    #[serde(rename = "connection_type")]
    ConnectionType {
        connection: String,
        /// Per-request comparison, not a hash or a session-wide transport hint.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache: Option<jcode_message_types::cache::CacheEvidence>,
    },

    /// Connection phase update (authenticating, connecting, waiting, etc.)
    ConnectionPhase { phase: String },

    /// A provider quota decision, with unknown fields explicitly reported as such.
    UsageLimit {
        provider: String,
        model: String,
        account: Option<String>,
        window: String,
        reset: String,
        action: String,
        target: Option<String>,
        message: String,
    },

    /// Provider-supplied human-readable transport detail for the current stream.
    StatusDetail { detail: String },
    PersistentTurn {
        state: jcode_message_types::PersistentTurnState,
    },

    /// Effective tier reported for a request, alongside its configured tier.
    ServiceTierReported {
        requested: Option<String>,
        tier: String,
    },
    SpeedReported {
        requested: Option<jcode_message_types::SpeedMode>,
        actual: jcode_message_types::SpeedMode,
    },

    /// Provider has finished the visible assistant message, but the turn may still be
    /// finalizing bookkeeping such as session IDs or completion trailers.
    ///
    /// `stop_reason` carries the provider's own reason when it supplied one
    /// (e.g. Anthropic `end_turn`, `tool_use`, `max_tokens`). It must be
    /// forwarded rather than dropped: `max_tokens` is the only signal that a
    /// turn was truncated by the output budget, and headless consumers
    /// (`run --ndjson`) have no other way to detect it.
    MessageEnd {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_reason: Option<String>,
    },

    /// A transient transport fault interrupted the provider stream mid-response
    /// and the provider is retrying the request from the top. The client must
    /// discard all partial output from the current attempt (streamed text,
    /// reasoning, in-progress tool calls) so the replayed response renders
    /// cleanly instead of duplicating.
    RetryRollback { attempt: u32, max: u32 },

    /// Upstream provider info (e.g., which provider OpenRouter routed to).
    /// A model-bearing observation describes the serving route, not a
    /// ModelChanged acknowledgement or a request to change the saved model.
    #[serde(rename = "upstream_provider")]
    UpstreamProvider {
        provider: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        auth_method: Option<jcode_provider_core::ServingAuth>,
    },

    SwarmStatus { members: Vec<SwarmMemberStatus> },
    FederatedRoster(crate::swarm_roster::RosterSnapshot),

    RosterStopQueued { id: u64, host: String },
    SwarmPlan {
        swarm_id: String,
        version: u64,
        items: Vec<PlanItem>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        participants: Vec<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<PlanGraphStatus>,
    },

    /// Plan proposal payload delivered to the coordinator.
    SwarmPlanProposal {
        swarm_id: String,
        proposer_session: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        proposer_name: Option<String>,
        items: Vec<PlanItem>,
        summary: String,
        proposal_key: String,
    },

    /// Rejection before a queued prompt is persisted.
    QueuedPromptRejected {
        id: u64,
        reason: QueuedPromptRejection,
        skill: String,
    },

    /// Snapshot of user-authored prompts still owned by the session queue.
    QueuedPrompts { id: u64, prompts: Vec<QueuedPrompt> },
    RolloutAdmission {
        hold: Option<crate::RolloutAdmissionHold>,
    },

    QueuedPromptRemoved {
        id: u64,
        prompt_id: String,
        outcome: QueuedPromptRemovalOutcome,
    },

    /// A queued prompt's content was replaced in place.
    QueuedPromptEdited {
        id: u64,
        prompt_id: String,
        outcome: QueuedPromptEditOutcome,
    },

    /// A soft interrupt was delivered to the model.
    SoftInterruptInjected {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        author: Option<jcode_session_types::MessageAuthor>,
        content: String,
        /// UTC Unix milliseconds of the stored message, if available.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp_ms: Option<i64>,
        /// Optional display role override for the injected content (e.g. "system")
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_role: Option<String>,
        /// `A` after stream, `B` with no tools, `C` between tools, `D` after all tools.
        point: String,
        /// Number of tools skipped (only for urgent interrupt at point C)
        #[serde(skip_serializing_if = "Option::is_none")]
        tools_skipped: Option<usize>,
        /// Caller IDs of the injected messages, in queue order.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        client_ids: Vec<String>,
    },

    /// Reply to a `cancel_soft_interrupts` that named `client_ids`. Decided
    /// under the queue lock, so an id is never both cancelled and injected.
    SoftInterruptsCancelled {
        id: u64,
        /// Requested ids that were still queued and are now removed.
        cancelled: Vec<String>,
        /// Requested ids that were not queued: already injected, or unknown.
        not_queued: Vec<String>,
    },

    /// Reply to `background_tool`.
    BackgroundToolResult {
        id: u64,
        /// A tool was executing and has been signalled to move to the
        /// background. A tool finishing in the same instant completes normally.
        moved: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_call_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_name: Option<String>,
    },

    /// Soft interrupts still queued when a turn ended. Sent immediately before
    /// the turn's terminal `done`/`error` on the same ordered stream.
    SoftInterruptQueue { pending: usize },

    /// Structured abnormal turn outcome, emitted before the terminal Done/Error.
    TurnStopped {
        reason: TurnStopReason,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_stop_reason: Option<String>,
    },

    /// Current turn was interrupted by explicit user cancel.
    ///
    /// This is rendered as a system/status notice (not assistant content),
    /// so it does not blend into streaming model output.
    Interrupted,

    /// The provider ended the turn without any visible assistant output,
    /// typically a model-side guardrail/refusal stop (e.g. Anthropic
    /// `stop_reason: "refusal"`), or a reasoning-only response with no final
    /// text. Rendered as a system notice so the user learns why no response
    /// arrived instead of the turn ending silently.
    ProviderGuardrail {
        /// Raw provider stop reason, when known (e.g. "refusal").
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_reason: Option<String>,
        /// Human-readable explanation for display.
        message: String,
    },

    /// The provider stopped a request, but jcode is retrying within the same turn.
    ProviderGuardrailRetry {
        turn_id: String,
        attempt: u32,
        max_attempts: u32,
    },

    /// Relevant memory was injected into the conversation
    MemoryInjected {
        /// Number of memories injected
        count: usize,
        /// Exact memory content that was injected
        #[serde(default)]
        prompt: String,
        /// Display-only version of the injected memory content.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_prompt: Option<String>,
        /// Character length of injected content
        #[serde(default)]
        prompt_chars: usize,
        /// Age of the precomputed memory payload at injection time
        #[serde(default)]
        computed_age_ms: u64,
        /// Display-only memory entries of a memory call or injection.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        memory: Option<Box<jcode_session_types::MemoryDisplay>>,
    },

    /// Memory activity state update for remote clients.
    MemoryActivity { activity: MemoryActivitySnapshot },

    /// Context compaction occurred (background summary or emergency drop)
    Compaction {
        /// What triggered it: "background", "hard_compact", "auto_recovery"
        trigger: String,
        /// What replaced the folded history: `summary`, `snapcompact`, `native`,
        /// or `drop` (emergency hard compaction). Absent from older daemons.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        method: Option<String>,
        /// Token count before compaction
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pre_tokens: Option<u64>,
        /// Token estimate after compaction was applied
        #[serde(default, skip_serializing_if = "Option::is_none")]
        post_tokens: Option<u64>,
        /// Approximate tokens saved by this compaction event
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_saved: Option<u64>,
        /// Time spent compacting in the background (0 for synchronous emergency compaction)
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        /// Number of messages dropped (for hard/emergency compaction)
        #[serde(default, skip_serializing_if = "Option::is_none")]
        messages_dropped: Option<usize>,
        /// Number of messages summarized or compacted by this event
        #[serde(default, skip_serializing_if = "Option::is_none")]
        messages_compacted: Option<usize>,
        /// Character count of the persisted summary after compaction
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary_chars: Option<usize>,
        /// Count of recent messages still kept verbatim after compaction
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_messages: Option<usize>,
        /// Ready-to-render transcript divider body (`label`, blank line, detail).
        ///
        /// Formatted by the daemon so every client, including the harness bridge
        /// that has no application foundation linked in, draws the exact same
        /// row as the one stored in history. Absent from older daemons.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        divider: Option<String>,
    },

    /// Background compaction started summarizing.
    ///
    /// Carries no result: clients render a running divider from it and replace
    /// it when the matching [`Self::Compaction`] arrives.
    CompactionStarted {
        /// Compaction trigger label, e.g. `reactive` or `idle_precompact`
        #[serde(default)]
        trigger: String,
        /// Estimated context tokens when the summary started
        #[serde(default)]
        pre_tokens: u64,
    },

    /// Message/turn completed
    Done { id: u64 },

    /// A context-only user message was appended and persisted. This is distinct
    /// from `done`: no model turn was started and no turn boundary should be
    /// emitted to API clients.
    ContextMessageAdded { id: u64 },

    /// Another client attached to this session started a turn with this
    /// message. Sent to every other live attachment so each window shows the
    /// prompt (or the auto-poke notice) instead of only the sender seeing it.
    PeerUserMessage { content: String },

    /// Replace provisional attachment markers once the message is durable.
    UserImageIds {
        original_content: String,
        content: String,
        image_ids: Vec<String>,
        /// One-based session ordinals, in the same order as `image_ids`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        image_ordinals: Vec<usize>,
    },

    /// Error occurred
    Error {
        id: u64,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_after_secs: Option<u64>,
    },

    /// Pong response
    Pong {
        id: u64,
        /// Native SSH protocol v1 supports opt-in disconnected turn continuation.
        /// Omitted by older daemons, which a new SSH bridge must reject.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        native_ssh_protocol: Option<u32>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        capabilities: Vec<String>,
        /// Authoritative connected non-headless users. None on older daemons.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user_connected_session_ids: Option<Vec<String>>,
        /// Live working directories for connected non-headless user sessions
        /// (needed when a fresh empty session is not yet persisted on disk).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user_connected_session_dirs: Option<std::collections::BTreeMap<String, String>>,
        /// Absent on older daemons and on streaming keepalives.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        daemon_identity: Option<DaemonIdentity>,
    },

    /// Current state (debug)
    State {
        id: u64,
        session_id: String,
        message_count: usize,
        is_processing: bool,
        /// Soft interrupts queued and not yet injected. Omitted by older daemons.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pending_soft_interrupts: Option<usize>,
        /// Structured inputs answerable on this attachment. Absent before attach or on older daemons.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pending_ask_ids: Option<Vec<String>>,
    },

    /// Response for debug command
    DebugResponse { id: u64, ok: bool, output: String },

    /// All enabled startup MCP servers have finished discovery for this session.
    #[serde(rename = "mcp_ready")]
    McpReady {
        session_id: String,
        tool_count: usize,
        failed_servers: Vec<String>,
    },

    /// MCP status update (sent after background MCP connections complete)
    McpStatus {
        /// Server names with tool counts in "name:count" format
        servers: Vec<String>,
    },

    /// Client debug command forwarded from debug socket to TUI
    ClientDebugRequest { id: u64, command: String },

    /// Session ID assigned
    #[serde(rename = "session")]
    SessionId { session_id: String },
    SessionClosed { id: u64, session_id: String, dropped_queued_prompts: u32 },
    /// Server requests that this client/session close itself.
    SessionCloseRequested { reason: String },

    /// An opted-in foreground client may close only this idle attachment,
    /// without losing drafts or queued work. Expiry is in Unix milliseconds.
    /// Never downgrade to the unconditional coordinator close for old clients.
    #[serde(rename = "mobile_session_close_requested")]
    MobileSessionCloseRequested {
        session_id: String,
        expires_at_ms: u64,
    },

    /// Session display title changed.
    SessionRenamed {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        display_title: String,
    },

    /// Full conversation history (response to GetHistory)
    #[serde(rename = "history")]
    History {
        id: u64,
        session_id: String,
        messages: Vec<HistoryMessage>,
        /// When set, `messages` holds only the messages after the first
        /// `messages_base_count` messages, which the client already has (it
        /// sent a matching `history_base`). Absent means a full transcript.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        messages_base_count: Option<usize>,
        /// `images` was omitted because it matches the client's advertised
        /// `history_base.images_fingerprint`; keep the local image set.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        images_unchanged: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<jcode_session_types::RenderedImage>,
        /// Provider name (e.g. "anthropic", "openai")
        #[serde(skip_serializing_if = "Option::is_none")]
        provider_name: Option<String>,
        /// Model name (e.g. "claude-sonnet-4-20250514")
        #[serde(skip_serializing_if = "Option::is_none")]
        provider_model: Option<String>,
        /// Available models for this provider
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        available_models: Vec<String>,
        /// Route metadata for available models
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        available_model_routes: Vec<jcode_provider_core::ModelRoute>,
        /// Authoritative service tiers from the live provider, including an empty unsupported list.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        available_service_tiers: Option<Vec<String>>,
        #[serde(default)]
        speed_mode: jcode_message_types::SpeedMode,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        speed_options: Vec<jcode_message_types::SpeedOption>,
        /// Connected MCP server names
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        mcp_servers: Vec<String>,
        /// Available skill names
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        skills: Vec<String>,
        /// Total session token usage (input, output)
        #[serde(skip_serializing_if = "Option::is_none")]
        total_tokens: Option<(u64, u64)>,
        /// Detailed persisted token usage totals for diagnostics and cache stats.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token_usage_totals: Option<TokenUsageTotals>,
        /// All session IDs on the server
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        all_sessions: Vec<String>,
        /// Number of connected clients
        #[serde(skip_serializing_if = "Option::is_none")]
        client_count: Option<usize>,
        /// Whether this session is in canary/self-dev mode
        #[serde(skip_serializing_if = "Option::is_none")]
        is_canary: Option<bool>,
        /// Server binary version string (e.g. "v0.1.123 (abc1234)")
        #[serde(skip_serializing_if = "Option::is_none")]
        server_version: Option<String>,
        /// Server name for multi-server support (e.g. "blazing")
        #[serde(skip_serializing_if = "Option::is_none")]
        server_name: Option<String>,
        /// Server icon for display (e.g. "🔥")
        #[serde(skip_serializing_if = "Option::is_none")]
        server_icon: Option<String>,
        /// Whether a newer server binary is available on disk
        #[serde(skip_serializing_if = "Option::is_none")]
        server_has_update: Option<bool>,
        /// Whether the session was interrupted mid-generation (crashed/disconnected while processing)
        #[serde(skip_serializing_if = "Option::is_none")]
        was_interrupted: Option<bool>,
        /// Server-owned reload recovery directive for this session, if a reconnect should continue automatically.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reload_recovery: Option<ReloadRecoverySnapshot>,
        /// Last observed actual connection type for this session (e.g. websocket, https/sse)
        #[serde(skip_serializing_if = "Option::is_none")]
        connection_type: Option<String>,
        /// Last observed provider-supplied status detail for this session.
        #[serde(skip_serializing_if = "Option::is_none")]
        status_detail: Option<String>,
        /// Upstream provider (e.g., which provider OpenRouter routed to, or calculated preference)
        #[serde(skip_serializing_if = "Option::is_none")]
        upstream_provider: Option<String>,
        /// Server-resolved billing credential for this session: `Oauth`
        /// (subscription) vs `ApiKey` (cost-based), or `None` when the active
        /// provider has no OAuth-vs-API-key distinction. Lets remote clients
        /// render usage/billing without re-deriving it from the provider name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resolved_credential: Option<jcode_provider_core::ResolvedCredential>,
        /// Authoritative selected model-provider OAuth account email, shared
        /// only while daemon usage telemetry is enabled. Never a credential.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_oauth_email: Option<ProviderOAuthEmail>,
        /// Masked effective OAuth email for account UI, independent of telemetry.
        /// Null clears an earlier identity. Never contains a raw email.
        #[serde(default)]
        provider_oauth_masked_email: Option<String>,
        /// Authoritative live provider OAuth account label, independent of telemetry.
        /// None means the provider has no known OAuth account label.
        #[serde(default)]
        provider_oauth_account_label: Option<String>,
        /// Label of the serving OAuth login or API key, without a provider prefix.
        /// The OAuth-only field above is retained for older clients.
        #[serde(default)]
        provider_account_label: Option<String>,
        /// Reasoning effort for providers that expose it
        #[serde(skip_serializing_if = "Option::is_none")]
        reasoning_effort: Option<String>,
        /// Service tier override for OpenAI models
        #[serde(skip_serializing_if = "Option::is_none")]
        service_tier: Option<String>,
        /// Session-scoped preferred model for subagents.
        #[serde(skip_serializing_if = "Option::is_none")]
        subagent_model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pinned_skill: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pinned_skills: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
        agent_model_overrides: std::collections::BTreeMap<String, String>,
        /// Session-scoped automatic review toggle.
        #[serde(skip_serializing_if = "Option::is_none")]
        autoreview_enabled: Option<bool>,
        /// Session-scoped automatic judge toggle.
        #[serde(skip_serializing_if = "Option::is_none")]
        autojudge_enabled: Option<bool>,
        /// Active compaction mode for this session
        #[serde(default)]
        compaction_mode: jcode_config_types::CompactionMode,
        /// Current live processing state for this session, if known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        activity: Option<SessionActivitySnapshot>,
        /// Session-scoped side panel pages and active focus state
        #[serde(default, skip_serializing_if = "snapshot_is_empty")]
        side_panel: SidePanelSnapshot,
        /// Session-scoped agent applet instances.
        #[serde(default, skip_serializing_if = "applets_is_empty")]
        applets: jcode_applet_types::AgentApplets,
    },

    #[serde(rename = "history_page")]
    HistoryPage {
        id: u64,
        session_id: String,
        fragments: Vec<serde_json::Value>,
        before: Option<String>,
    },

    #[serde(rename = "prompt_previews")]
    PromptPreviews {
        id: u64,
        session_id: String,
        /// Owner prompts in the session, so the client can size its rail.
        total: usize,
        previews: Vec<crate::PromptPreview>,
    },

    #[serde(rename = "history_image_chunk")]
    HistoryImageChunk {
        id: u64,
        session_id: String,
        key: String,
        offset: usize,
        total: usize,
        data: String,
    },

    #[serde(rename = "session_images")]
    SessionImages {
        id: u64,
        session_id: String,
        images: Vec<serde_json::Value>,
    },

    #[serde(rename = "session_image")]
    SessionImage {
        id: u64,
        session_id: String,
        image_id: String,
        media_type: String,
        offset: usize,
        total: usize,
        data: String,
    },

    #[serde(rename = "context_breakdown")]
    ContextBreakdown {
        id: u64,
        #[serde(flatten)]
        breakdown: jcode_session_types::ContextBreakdown,
    },

    #[serde(rename = "shake_tools")]
    ShakeTools {
        id: u64,
        session_id: String,
        result: jcode_session_types::ShakeToolsResult,
    },

    /// Expanded compacted-history window (response to GetCompactedHistory).
    #[serde(rename = "compacted_history")]
    CompactedHistory {
        id: u64,
        session_id: String,
        messages: Vec<HistoryMessage>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<jcode_session_types::RenderedImage>,
        compacted_total: usize,
        compacted_visible: usize,
        compacted_remaining: usize,
        #[serde(default)]
        compacted_hidden_prompts: usize,
    },

    /// Side panel state changed for the active session
    #[serde(rename = "side_panel_state")]
    SidePanelState { snapshot: SidePanelSnapshot },

    /// Agent applet instances changed for the active session (full snapshot).
    #[serde(rename = "applet_state")]
    AppletState {
        session_id: String,
        snapshot: jcode_applet_types::AgentApplets,
    },

    /// Server is reloading (clients should reconnect)
    #[serde(rename = "reloading")]
    Reloading {
        /// New socket path to connect to (if different)
        #[serde(skip_serializing_if = "Option::is_none")]
        new_socket: Option<String>,
        /// Correlates reconnect to the listener that completed this handoff.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reload_id: Option<String>,
    },

    /// Progress update during server reload
    #[serde(rename = "reload_progress")]
    ReloadProgress {
        /// Step name (e.g., "git_pull", "cargo_build", "exec")
        step: String,
        /// Human-readable message
        message: String,
        /// Whether this step succeeded (None = in progress)
        #[serde(skip_serializing_if = "Option::is_none")]
        success: Option<bool>,
        /// Output from the step (stdout/stderr)
        #[serde(skip_serializing_if = "Option::is_none")]
        output: Option<String>,
    },

    /// Session context cap changed, including the authoritative budget.
    #[serde(rename = "context_cap_changed")]
    ContextCapChanged {
        id: u64,
        session_id: String,
        /// Normalized override, null when cleared.
        max_context_tokens: Option<usize>,
        effective_budget: usize,
    },

    /// Session reactive compaction threshold override changed.
    #[serde(rename = "compaction_threshold_changed")]
    CompactionThresholdChanged {
        id: u64,
        session_id: String,
        /// Normalized override, null when cleared.
        threshold_tokens: Option<usize>,
        /// Resolved reactive trigger after the override; null when the session
        /// is not in reactive compaction mode.
        effective_threshold: Option<usize>,
    },

    /// Model changed (response to cycle_model)
    #[serde(rename = "model_changed")]
    ModelChanged {
        id: u64,
        model: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        provider_name: Option<String>,
        /// The server's resolved context window for the active route, in tokens.
        ///
        /// A remote client cannot derive this itself: its local provider is an
        /// inert placeholder with no model catalog, so asking it returns the
        /// generic 200K default. The server owns the real provider, so it
        /// reports the number directly. Measured on a pinned
        /// `stealth/space-bunny-alpha@Stealth` route whose catalog entry carries
        /// context_length 1000000, the panel showed 200000 with this absent.
        ///
        /// Omitted when unknown, so older peers stay compatible.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_window: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        /// Credential the switched-to route will bill against (OAuth vs API
        /// key). Lets clients update the auth badge on an OAuth<->API switch.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resolved_credential: Option<jcode_provider_core::ResolvedCredential>,
        /// Effective OAuth identity for the selected model-provider account.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_oauth_email: Option<ProviderOAuthEmail>,
        /// Masked effective OAuth email for account UI, independent of telemetry.
        /// Null clears an earlier identity. Never contains a raw email.
        #[serde(default)]
        provider_oauth_masked_email: Option<String>,
        /// Authoritative live provider OAuth account label, independent of telemetry.
        /// None means the provider has no known OAuth account label.
        #[serde(default)]
        provider_oauth_account_label: Option<String>,
        /// Effort the switched-to model runs with. A switch can clear an
        /// effort the new model does not advertise, so clients must not keep
        /// showing the old one. Always serialized (`null` = no effort) so a
        /// client can tell "cleared" from an older server that omits it.
        #[serde(default)]
        reasoning_effort: Option<String>,
    },

    /// A model switch was accepted but cannot apply until the running turn
    /// ends. The session keeps running its current model until a later
    /// `model_changed` carrying the same `id` (or `model_change_cancelled`)
    /// settles it.
    #[serde(rename = "model_change_pending")]
    ModelChangePending {
        id: u64,
        /// The model the switch will move to, or a short description when
        /// the target is only known once it applies (cycling).
        model: String,
    },

    /// A pending model switch will not apply: the user withdrew it, a newer
    /// request replaced it, or the session ended. `id` is the id of the
    /// request that settled it, `pending_id` the id of the switch itself.
    #[serde(rename = "model_change_cancelled")]
    ModelChangeCancelled {
        id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pending_id: Option<u64>,
        /// None when nothing was pending.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },

    /// Reasoning effort changed (response to set_reasoning_effort)
    #[serde(rename = "reasoning_effort_changed")]
    ReasoningEffortChanged {
        id: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
        /// Updated model ID when changing effort switches to a sibling model
        /// variant (for example Antigravity `gemini-4-neon-low` -> `gemini-4-neon-medium`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },

    /// Service tier changed (response to set_service_tier)
    #[serde(rename = "service_tier_changed")]
    ServiceTierChanged {
        id: u64,
        /// Accepted but waiting for access to session configuration, not applied.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pending: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        service_tier: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },

    #[serde(rename = "speed_mode_changed")]
    SpeedModeChanged {
        id: u64,
        speed_mode: jcode_message_types::SpeedMode,
        speed_options: Vec<jcode_message_types::SpeedOption>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },

    /// Transport changed (response to set_transport)
    #[serde(rename = "transport_changed")]
    TransportChanged {
        id: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        transport: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },

    /// Compaction mode changed (response to set_compaction_mode)
    #[serde(rename = "compaction_mode_changed")]
    CompactionModeChanged {
        id: u64,
        mode: jcode_config_types::CompactionMode,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },

    /// Usage delta for a route, independent of catalog availability or Agent locks.
    #[serde(rename = "model_usage_updated")]
    ModelUsageUpdated {
        route: jcode_provider_core::ModelRoute,
    },

    /// Available models updated (pushed after auth changes)
    #[serde(rename = "available_models_updated")]
    AvailableModelsUpdated {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_model: Option<String>,
        available_models: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        available_model_routes: Vec<jcode_provider_core::ModelRoute>,
    },

    /// Notification from another agent (file conflict, message, shared context)
    #[serde(rename = "notification")]
    Notification {
        /// Session ID of the agent that triggered the notification
        from_session: String,
        /// Friendly name of the agent (e.g., "fox")
        #[serde(skip_serializing_if = "Option::is_none")]
        from_name: Option<String>,
        /// Type of notification
        notification_type: NotificationType,
        /// Human-readable message describing what happened
        message: String,
    },

    /// External transcript text targeted at the active TUI input.
    #[serde(rename = "transcript")]
    Transcript { text: String, mode: TranscriptMode },

    /// Push-to-talk captured outside this client (e.g. `jcode companion`).
    #[serde(rename = "voice_activity")]
    VoiceActivity { activity: VoiceActivity },

    /// Completed `!cmd` shell execution for a connected remote client.
    #[serde(rename = "input_shell_result")]
    InputShellResult { result: InputShellResult },

    /// Response to comm_read request
    #[serde(rename = "comm_context")]
    CommContext {
        id: u64,
        /// Shared context entries
        entries: Vec<ContextEntry>,
    },

    CommMembers {
        id: u64, members: Vec<AgentInfo>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        federated: Vec<crate::swarm_roster::RosterRow>,
    },
    #[serde(rename = "comm_swarms")]
    CommSwarms { id: u64, swarms: Vec<SwarmInfo> },

    /// Response to comm_list_channels request
    #[serde(rename = "comm_channels")]
    CommChannels {
        id: u64,
        channels: Vec<SwarmChannelInfo>,
    },

    /// Response to comm_summary request
    #[serde(rename = "comm_summary_response")]
    CommSummaryResponse {
        id: u64,
        session_id: String,
        tool_calls: Vec<ToolCallSummary>,
        /// Missing only on older daemons, which did not distinguish empty from unavailable.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        snapshot: Option<CommToolCallSnapshot>,
    },

    /// Response to comm_status request
    #[serde(rename = "comm_status_response")]
    CommStatusResponse {
        id: u64,
        snapshot: AgentStatusSnapshot,
    },

    /// Response to comm_report request
    #[serde(rename = "comm_report_response")]
    CommReportResponse {
        id: u64,
        status: String,
        message: String,
    },

    /// Response to comm_plan_status request
    #[serde(rename = "comm_plan_status_response")]
    CommPlanStatusResponse { id: u64, summary: PlanGraphStatus },

    /// Response to comm_assign_task request
    #[serde(rename = "comm_assign_task_response")]
    CommAssignTaskResponse {
        id: u64,
        task_id: String,
        target_session: String,
    },

    /// Response to comm_task_control request
    #[serde(rename = "comm_task_control_response")]
    CommTaskControlResponse {
        id: u64,
        action: String,
        task_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_session: Option<String>,
        status: String,
        summary: PlanGraphStatus,
    },

    /// Response to comm_read_context request
    #[serde(rename = "comm_context_history")]
    CommContextHistory {
        id: u64,
        session_id: String,
        messages: Vec<HistoryMessage>,
    },

    /// Response to comm_spawn request
    #[serde(rename = "comm_spawn_response")]
    CommSpawnResponse {
        id: u64,
        session_id: String,
        new_session_id: String,
        #[serde(default)]
        isolation: jcode_session_types::WorkerIsolation,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        working_dir: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worker_speed: Option<jcode_message_types::WorkerSpeedStatus>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tools: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        approval_notes: Vec<String>,
    },
    #[serde(rename = "comm_worker_control_response")]
    CommWorkerControlResponse {
        id: u64,
        target_session: String,
        scheduled: bool,
        message: String,
    },
    /// Response to comm_list_models request
    #[serde(rename = "comm_list_models_response")]
    CommListModelsResponse {
        id: u64,
        /// The coordinator's currently active model (spawn default when no
        /// override is configured or requested).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        current_model: Option<String>,
        /// The configured `agents.swarm_model` pin, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        configured_swarm_model: Option<String>,
        /// All model routes known to the server (model + provider + auth
        /// method + availability + rough cost estimate).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        model_routes: Vec<jcode_provider_core::ModelRoute>,
    },

    /// Response to comm_await_members request
    #[serde(rename = "comm_await_members_response")]
    CommAwaitMembersResponse {
        id: u64,
        /// Whether the condition was met (false = timed out)
        completed: bool,
        /// Final status of each watched member
        members: Vec<AwaitedMemberStatus>,
        /// Human-readable summary
        summary: String,
        /// True when the wait was handed off to a detached background watcher.
        /// In that case `members`/`completed` describe the current snapshot, not
        /// a final result; completion is delivered later via notify/wake.
        #[serde(default)]
        background_started: bool,
    },

    /// Response to split request — new session created with cloned conversation
    #[serde(rename = "split_response")]
    SplitResponse {
        id: u64,
        new_session_id: String,
        new_session_name: String,
    },

    #[serde(rename = "side_question_forked")]
    SideQuestionForked {
        id: u64,
        topic: jcode_session_types::SideQuestionTopic,
    },

    #[serde(rename = "side_questions")]
    SideQuestions {
        id: u64,
        topics: Vec<jcode_session_types::SideQuestionTopic>,
    },

    #[serde(rename = "side_question_history")]
    SideQuestionHistory {
        id: u64,
        session_id: String,
        messages: Vec<jcode_session_types::RenderedMessage>,
    },

    /// Response to compact request — context compaction status
    #[serde(rename = "compact_result")]
    CompactResult {
        id: u64,
        /// Human-readable status message
        message: String,
        /// Whether compaction was started successfully
        success: bool,
    },

    /// Response to resume_all_sessions — summary of which sessions were continued.
    #[serde(rename = "resume_all_result")]
    ResumeAllResult {
        id: u64,
        /// Number of live sessions that were continued by this request.
        resumed: usize,
        /// Number of live sessions inspected but skipped (idle/complete/busy).
        skipped: usize,
        /// Friendly names (or short ids) of the sessions that were continued.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        resumed_sessions: Vec<String>,
        /// Human-readable summary suitable for direct display.
        message: String,
    },

    /// Current snapshot of the ask. A higher revision replaces the prior card.
    /// Reply with `Request::AskUserResponse`.
    #[serde(rename = "ask_user_request")]
    AskUserRequest {
        request_id: String,
        questions: Vec<AskQuestion>,
        tool_call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        requester_label: Option<String>,
        /// Who may answer; older daemons omit it, which means a plain question.
        #[serde(default, skip_serializing_if = "AskKind::is_question")]
        kind: AskKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revision: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body: Option<Box<jcode_applet_types::View>>,
        /// Set when an attached client opened the ask, not the session's agent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        opened_by: Option<AskOpener>,
    },

    /// Reply to `client_ask_open` or `client_ask_update`. `created` is false
    /// when the key was already open; nothing changed then.
    #[serde(rename = "client_ask_state")]
    ClientAskState {
        id: u64,
        request_id: String,
        revision: u64,
        created: bool,
    },

    /// Reply to `client_ask_list`.
    #[serde(rename = "client_asks")]
    ClientAsks {
        id: u64,
        open: Vec<crate::OpenClientAsk>,
        /// Records of answered client asks, oldest first, from the stored
        /// transcript, so they survive a daemon restart.
        resolved: Vec<AskRecord>,
    },

    /// An ask a client opened in this session ended. Pushed to every client
    /// attached to the session; the opener matches `request_id` or `key`.
    #[serde(rename = "client_ask_resolved")]
    ClientAskResolved {
        session_id: String,
        request_id: String,
        opened_by: AskOpener,
        resolution: crate::ClientAskResolution,
    },

    /// An `ask_user_request` this client was shown no longer takes an answer:
    /// it was answered on another client or its call stopped. Close its card.
    #[serde(rename = "ask_closed")]
    AskClosed {
        request_id: String,
        closure: AskClosure,
    },

    #[serde(rename = "ask_settled")]
    AskSettled {
        tool_call_id: String,
        record: Box<jcode_session_types::AskRecord>,
    },

    #[serde(rename = "ask_answer_rejected")]
    AskAnswerRejected {
        id: u64,
        reason: crate::AskAnswerRejection,
    },

    /// The routing policy chose the account for the turn just decided.
    /// `pending` names an account a warm session would move to at its next
    /// cache-cold seam, so the header chip can show the intended move.
    #[serde(rename = "routing_decision")]
    RoutingDecision {
        account: String,
        reason: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        warnings: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pending: Option<String>,
    },

    /// The turn is held until the user answers. Reply with
    /// `Request::RoutingGateAnswer` carrying the same `gate_id`.
    #[serde(rename = "routing_gate")]
    RoutingGate {
        gate_id: String,
        reason: String,
        options: Vec<RoutingGateOption>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<crate::RoutingGateLimit>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wait: Option<crate::RoutingGateWait>,
    },

    /// A gate was answered or abandoned. Clients close the matching view.
    #[serde(rename = "routing_gate_closed")]
    RoutingGateClosed { gate_id: String },

    /// Text answer to `Request::RoutingIntent`, ready to print.
    #[serde(rename = "routing_status")]
    RoutingStatus { id: u64, text: String },
    RoutePinStatus {
        id: u64,
        pin: Option<crate::routing::RoutingRoutePin>,
    },

    /// Answer to `Request::RoutingView` or `Request::SetRoutingMultiplier`.
    #[serde(rename = "routing_view")]
    RoutingView { id: u64, view: RoutingView },

    /// Answer to `Request::ListSkills`: one `/skills` listing entry per skill.
    #[serde(rename = "skill_list")]
    SkillList {
        id: u64,
        skills: Vec<serde_json::Value>,
    },

    /// Answer to `desktop_state_get` / `desktop_state_subscribe`.
    #[serde(rename = "desktop_state")]
    DesktopState {
        id: u64,
        space: String,
        rev: u64,
        entries: Vec<DesktopStateEntry>,
    },

    /// A `desktop_state_put` was applied. `entries` are what changed.
    #[serde(rename = "desktop_state_applied")]
    DesktopStateApplied {
        id: u64,
        space: String,
        rev: u64,
        entries: Vec<DesktopStateEntry>,
    },

    /// A `desktop_state_put` lost to another writer. `entries` is what changed
    /// since the request's `expected_rev` (all live entries when `full`).
    #[serde(rename = "desktop_state_conflict")]
    DesktopStateConflict {
        id: u64,
        space: String,
        rev: u64,
        full: bool,
        entries: Vec<DesktopStateEntry>,
    },

    /// A `desktop_state_put` was refused; nothing was stored.
    #[serde(rename = "desktop_state_rejected")]
    DesktopStateRejected {
        id: u64,
        reason: DesktopStateRejection,
        message: String,
    },

    /// Snapshot of active watched sessions. id 0 denotes an unsolicited change.
    #[serde(rename = "desktop_state_activity")]
    DesktopStateActivity {
        id: u64,
        revision: u64,
        active: Vec<String>,
    },

    /// Pushed to subscribers when another connection changed the space.
    #[serde(rename = "desktop_state_changed")]
    DesktopStateChanged {
        space: String,
        rev: u64,
        device: String,
        entries: Vec<DesktopStateEntry>,
    },

    /// Skill suggestion and pinned-mode states for a session. Pushed on every
    /// change and once on attach. Display-only, never model input.
    #[serde(rename = "skill_advice")]
    SkillAdvice {
        session_id: String,
        #[serde(flatten)]
        advice: crate::SkillAdvice,
    },

    /// A running command is waiting for stdin input from the user
    #[serde(rename = "stdin_request")]
    StdinRequest {
        /// Unique request ID for matching the response
        request_id: String,
        /// The last line(s) of output (the prompt, e.g. "Password: ")
        prompt: String,
        /// Whether the input should be masked (password field)
        #[serde(default)]
        is_password: bool,
        /// Tool call ID this is associated with
        tool_call_id: String,
    },
}
