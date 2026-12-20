use crate::id::{extract_session_name, new_id, new_memorable_session_id_avoiding};
use crate::message::{ContentBlock, Message, Role};
use crate::storage::active_pids_dir;
pub use crate::storage::{
    SessionCounts, SessionPresence, active_session_ids, find_active_session_id_by_pid,
    mark_streaming, session_counts, session_presence, streaming_session_ids, unmark_streaming,
    user_session_counts, user_session_presence,
};

mod streaming;
mod window_closures;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;
pub use streaming::StreamingGuard;
pub use window_closures::{clear_window_closed, recent_window_closures, record_window_closed};

mod account_route;
mod worker_model_approval;
pub use worker_model_approval::WorkerModelApproval;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct AuthorizedWorkerModel {
    worker_id: String,
    selection: WorkerModelApproval,
}

mod accessors;
mod agent_models;
mod inherit;
pub use inherit::Inherit;
mod settings;
pub use settings::{
    Autonomy, CacheClock, ImportedStamps, Limits, Lineage, RequestCacheDomain, Route, SpeedState,
    SwarmWorkerSetup, Titles, WorkerRouting, Workspace,
};
mod catalog_activity;
mod crash;
mod initial_context;
pub use agent_models::AgentModelOverrides;
mod background_receipts;
mod journal;
pub use background_receipts::store_background_receipts;
mod open_ask_history;
pub use open_ask_history::store_open_ask;
mod load_telemetry;
mod maintenance;
mod memory_profile;
mod model;
mod parallel_messages;
pub use parallel_messages::enable_daemon_snapshot_sharing;
mod persistence;
mod pinned_skill;
mod spawn_budget;
mod spawn_modes;
mod swarm_replay;
pub use spawn_modes::resolve_spawn_modes;
mod presence;
pub mod prewarm;
mod prewarm_store;
mod prompt_inputs;
mod reload_handoff;
mod render;
mod storage_paths;
#[cfg(any(test, feature = "test-support"))]
mod test_support;
mod usage;
pub use crash::{
    CrashedSessionsInfo, detect_crashed_sessions, find_recent_crashed_sessions,
    find_session_by_name_or_id, recover_crashed_sessions, recover_crashed_sessions_by_ids,
};
pub use jcode_session_types::{
    EnvSnapshot, GitState, RELOAD_INTERRUPTED_MARKER, SessionImproveMode, SessionStatus,
    StoredCompactionState, StoredDisplayRole, StoredMemoryInjection, StoredMessage,
    StoredTokenUsage, strip_reload_interruption_marker,
};
#[cfg(test)]
use journal::SessionJournalMeta;
use journal::{PersistVectorMode, SessionPersistState};
pub use maintenance::prune_old_session_backups;
pub use memory_profile::SessionMemoryProfileSnapshot;
use memory_profile::{
    ContentBlockMemoryStats, SessionMemoryProfileCache, stored_message_json_bytes,
    summarize_blocks, summarize_message_content,
};
pub(crate) use model::SESSION_CONTEXT_PREFIX;
pub use model::{StoredReplayEvent, StoredReplayEventKind};
pub use prompt_inputs::{PersistedPromptInputs, load_prompt_inputs, save_prompt_inputs};
pub use render::{
    CACHE_COLD_DIVIDER_METHOD, OwnerPrompt, RenderedCompactedHistoryInfo, RenderedImage,
    RenderedImageAnchor, RenderedImageSource, RenderedMessage, compaction_divider_content,
    has_rendered_images, is_attached_image_label_text, is_owner_prompt_row, last_user_prompt,
    render_clean_history, render_images, render_messages, render_messages_and_images,
    render_messages_and_images_with_compacted_history, render_messages_and_images_with_ids,
    summarize_message_tool_calls, summarize_tool_calls, tool_result_for_display,
};
pub use storage_paths::session_journal_path_from_snapshot;
pub use usage::stored_token_usage;
pub(crate) mod resume_cache;
pub use reload_handoff::{
    has_reload_handoff, prune_expired_reload_handoffs, remove_reload_handoff, save_reload_handoff,
};
use storage_paths::estimate_json_bytes;
#[cfg(test)]
pub(crate) use storage_paths::session_path_in_dir;
pub use storage_paths::{session_exists, session_journal_path, session_path, tool_result_dir};
pub use {jcode_session_types::prompt_title, persistence::drain_saves_for_shutdown};

#[path = "session/message_helpers.rs"]
mod message_helpers;
pub use message_helpers::{
    derive_session_provider_key, is_initial_session_context_message, is_scheduled_task_message,
};
pub(crate) use message_helpers::{display_role, is_visible_conversation_message};
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredSpeedSelection {
    pub mode: jcode_provider_core::SpeedMode,
    pub model: String,
    pub route: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    id: String,
    /// Set before the first snapshot, never changed by journal updates.
    /// Even without visible messages the phone needs this session's metadata.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub created_from_phone: bool,
    parent_id: Option<String>,
    title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    custom_title: Option<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    /// Set at creation for autonomous runs that are not swarm workers.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    agent_started: bool,
    /// Immutable after the initial fork. Hidden is visibility, not provenance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    side_question_message_start: Option<usize>,
    /// Kept in the header for bounded session metadata reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    spawn_grant: Option<jcode_session_types::SpawnGrant>,
    #[serde(default)]
    worker_isolation: jcode_session_types::WorkerIsolation,
    #[serde(deserialize_with = "parallel_messages::deserialize")]
    messages: Vec<StoredMessage>,
    /// Full assembled system prompt replacement, including an intentionally empty prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    system_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pinned_skill: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pinned_skills: Vec<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pinned_skill_arguments: std::collections::BTreeMap<String, String>,
    /// Before this offset, the old renderer sent only the last run of mode
    /// notices. Freeze that projection when appending the first new notice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    legacy_mode_prefix_len: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_allowlist: Option<Vec<String>>,
    /// Durable logical input turn identity for per-route usage deduplication.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model_usage_turn_id: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "jcode_session_types::UnknownSpendTotals::is_empty"
    )]
    unknown_spend: jcode_session_types::UnknownSpendTotals,
    /// IDs of messages followed by an accepted response with no history row.
    /// Use IDs, not positions, so rewinds and replacements cannot move a gap.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    omitted_response_after: BTreeSet<String>,
    /// Persisted compacted-view state so reload/resume can continue using the
    /// active summary + recent tail instead of re-sending the full transcript.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Shared with persistence metadata and session clones. Mutation must use
    /// Arc::make_mut so exported/redacted or forked views remain isolated.
    compaction: Option<std::sync::Arc<StoredCompactionState>>,
    /// Provider-specific session ID (e.g., Claude Code CLI session for resume)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provider_session_id: Option<String>,
    /// Stable provider/profile key for session-source filtering (e.g. "openai",
    /// "opencode", "opencode-go").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provider_key: Option<String>,
    /// Model identifier for this session (e.g., "gpt-5.2-codex")
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    /// API method/runtime route used to select this model (e.g. "openrouter",
    /// "openai-compatible:nvidia-nim", "openai-api").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    route_api_method: Option<String>,
    /// This relay route is an automatic pool source, not a manual account pin.
    /// A label alone (including in older snapshots) never grants permission.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_account_failover: bool,
    /// A first-run model default, independent of consent to change accounts.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_model_fallback: bool,
    /// Provider reasoning/thinking effort for this session (e.g., OpenAI low|medium|high|xhigh).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    speed_selection: Option<StoredSpeedSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    worker_speed: Option<jcode_message_types::WorkerSpeedStatus>,
    /// This session was spawned as a swarm worker, not a user-started session.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    is_swarm_worker: bool,
    /// Owner approval for one effective model and effort on this worker only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    worker_model_approval: Option<AuthorizedWorkerModel>,
    /// Per-session context ceiling. Missing values follow the global cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context_cap: Option<usize>,
    /// Per-session reactive compaction trigger in tokens. Missing follows config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compaction_threshold: Option<usize>,
    /// Optional fixed model to use for subagents launched from this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    subagent_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    routed_key_account: Option<String>,
    /// Session worker routing. Missing keys follow saved global defaults.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    agent_model_overrides: AgentModelOverrides,
    /// Agent profile chosen when the session was created (see
    /// `jcode_base::agent_profile`). Re-applied from here on restore.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    agent_profile: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "jcode_session_types::SpawnUsage::is_empty"
    )]
    spawn_usage: jcode_session_types::SpawnUsage,
    /// Last requested `/improve` mode for this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    improve_mode: Option<SessionImproveMode>,
    /// Whether automatic end-of-turn review is enabled for this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    autoreview_enabled: Option<bool>,
    /// Whether automatic end-of-turn judging is enabled for this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    autojudge_enabled: Option<bool>,
    /// Whether this session is a canary session (testing new builds)
    #[serde(default)]
    is_canary: bool,
    /// Build hash this session is testing (if canary)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    testing_build: Option<String>,
    /// Execution runtime this session was created under, e.g. "serverless".
    /// Lets the resume list mark sessions that ran outside the local machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    runtime: Option<String>,
    /// Working directory (for self-dev detection)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    working_dir: Option<String>,
    /// First session directory, retained when the session moves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    original_working_dir: Option<String>,
    /// Memorable short name (e.g., "fox", "oak")
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short_name: Option<String>,
    /// Session exit status - why it ended (if not active)
    #[serde(default)]
    status: SessionStatus,
    /// PID of the process that last owned this session (for crash detection)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_pid: Option<u32>,
    /// Last time the session was marked active
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_active_at: Option<DateTime<Utc>>,
    /// Wall-clock time of the last provider request that wrote or refreshed the
    /// prompt cache. Persisted (unlike the compaction manager's in-memory
    /// clock) so the cold-cache shake still fires after a daemon reload, exec,
    /// or session resume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_provider_request_at: Option<DateTime<Utc>>,
    /// Route at dispatch, not the latest selection (which can change between turns).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_provider_cache_domain: Option<RequestCacheDomain>,
    /// Cache touch already handled by a completed cold-cache compaction.
    /// Unfinished work can be retried after reload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_cache_expiry_compaction_for: Option<DateTime<Utc>>,
    /// Whether this is a debug/test session (created via debug socket)
    #[serde(default)]
    is_debug: bool,
    /// A hidden session is a `/btw` side-question fork: it lives on disk and
    /// can be resumed by id, but the session list skips it until the user
    /// promotes it to a real chat.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
    /// Whether this session has been saved/bookmarked by the user
    #[serde(default)]
    saved: bool,
    /// Optional user-provided label for saved sessions
    #[serde(default, skip_serializing_if = "Option::is_none")]
    save_label: Option<String>,
    /// Environment snapshots for post-mortem debugging
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    env_snapshots: Vec<EnvSnapshot>,
    /// Memory injection events (for replay visualization)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    memory_injections: Vec<StoredMemoryInjection>,
    /// Non-conversation UI/state events persisted for higher-fidelity replay.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    replay_events: Vec<StoredReplayEvent>,
    /// Migration epoch of the machine move that delivered this copy
    /// (`jcode cloud move` / `return`). Zero for sessions that never moved.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    migration_epoch: u64,
    #[serde(skip)]
    ephemeral: bool,
    #[serde(skip)]
    persist_state: SessionPersistState,
    /// Set by the gateway, never by the transcript or client.
    #[serde(skip)]
    externally_stored: bool,
    #[serde(skip)]
    provider_messages_cache: Vec<Message>,
    #[serde(skip)]
    provider_message_prefix_hashes_cache: Vec<u64>,
    #[serde(skip)]
    provider_messages_cache_len: usize,
    // Handoffs can request inference immediately, before any append invalidates
    // the empty, non-serialized message and prefix-hash caches.
    #[serde(skip, default = "uncached_provider_messages")]
    provider_messages_cache_mode: PersistVectorMode,
    #[serde(skip)]
    memory_profile_cache: SessionMemoryProfileCache,
    #[serde(skip)]
    memory_profile_dirty: bool,
}

fn uncached_provider_messages() -> PersistVectorMode {
    PersistVectorMode::Full
}

#[derive(Debug, Deserialize)]
struct SessionMessageId {
    id: String,
}

#[derive(Debug, Deserialize)]
struct SessionStartupStub {
    id: String,
    #[serde(default)]
    messages: Vec<SessionMessageId>,
    #[serde(default)]
    created_from_phone: bool,
    #[serde(default)]
    parent_id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    custom_title: Option<String>,
    #[serde(default)]
    system_prompt: Option<String>,
    #[serde(default)]
    pinned_skill: Option<String>,
    #[serde(default)]
    pinned_skills: Vec<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pinned_skill_arguments: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    legacy_mode_prefix_len: Option<usize>,
    tool_allowlist: Option<Vec<String>>,
    #[serde(default)]
    omitted_response_after: BTreeSet<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    #[serde(default)]
    compaction: Option<std::sync::Arc<StoredCompactionState>>,
    #[serde(default)]
    provider_session_id: Option<String>,
    #[serde(default)]
    provider_key: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    route_api_method: Option<String>,
    #[serde(default)]
    allow_account_failover: bool,
    #[serde(default)]
    allow_model_fallback: bool,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default)]
    speed_selection: Option<StoredSpeedSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    worker_speed: Option<jcode_message_types::WorkerSpeedStatus>,
    #[serde(default)]
    is_swarm_worker: bool,
    #[serde(default)]
    agent_started: bool,
    #[serde(default)]
    worker_model_approval: Option<AuthorizedWorkerModel>,
    #[serde(default)]
    context_cap: Option<usize>,
    #[serde(default)]
    compaction_threshold: Option<usize>,
    #[serde(default)]
    subagent_model: Option<String>,
    routed_key_account: Option<String>,
    #[serde(default)]
    agent_model_overrides: AgentModelOverrides,
    #[serde(default)]
    agent_profile: Option<String>,
    #[serde(default)]
    spawn_grant: Option<jcode_session_types::SpawnGrant>,
    #[serde(default)]
    worker_isolation: jcode_session_types::WorkerIsolation,
    #[serde(default)]
    spawn_usage: jcode_session_types::SpawnUsage,
    #[serde(default)]
    improve_mode: Option<SessionImproveMode>,
    #[serde(default)]
    autoreview_enabled: Option<bool>,
    #[serde(default)]
    autojudge_enabled: Option<bool>,
    #[serde(default)]
    is_canary: bool,
    #[serde(default)]
    testing_build: Option<String>,
    #[serde(default)]
    runtime: Option<String>,
    #[serde(default)]
    working_dir: Option<String>,
    #[serde(default)]
    original_working_dir: Option<String>,
    #[serde(default)]
    short_name: Option<String>,
    #[serde(default)]
    status: SessionStatus,
    #[serde(default)]
    last_pid: Option<u32>,
    #[serde(default)]
    last_active_at: Option<DateTime<Utc>>,
    #[serde(default)]
    is_debug: bool,
    #[serde(default)]
    hidden: bool,
    #[serde(default)]
    side_question_message_start: Option<usize>,
    #[serde(default)]
    saved: bool,
    #[serde(default)]
    save_label: Option<String>,
    #[serde(default)]
    migration_epoch: u64,
}

const MAX_SESSION_JOURNAL_BYTES: u64 = 512 * 1024;

/// Max number of environment snapshots to retain per session
const MAX_ENV_SNAPSHOTS: usize = 8;

fn current_working_dir_string() -> Option<String> {
    std::env::current_dir()
        .ok()
        .map(|p| p.to_string_lossy().to_string())
}

fn env_flag_enabled(name: &str) -> bool {
    jcode_env::var(name)
        .map(|v| {
            let trimmed = v.trim();
            !trimmed.is_empty() && trimmed != "0" && !trimmed.eq_ignore_ascii_case("false")
        })
        .unwrap_or(false)
}

fn default_is_test_session() -> bool {
    env_flag_enabled("JCODE_TEST_SESSION")
}

fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

#[derive(Default)]
struct MessageMeta {
    tool_duration_ms: Option<u64>,
    token_usage: Option<StoredTokenUsage>,
    display_role: Option<StoredDisplayRole>,
    codemode: Option<Box<jcode_session_types::CodemodeSummary>>,
    ask: Option<Box<jcode_session_types::AskRecord>>,
    memory: Option<Box<jcode_session_types::MemoryDisplay>>,
}

/// Runtime label for new sessions, from the environment `--serverless` sets.
fn current_runtime_label() -> Option<String> {
    let value = match jcode_env::var("JCODE_SERVERLESS_RUNTIME") {
        Ok(value) => value,
        Err(std::env::VarError::NotPresent) => return None,
        Err(std::env::VarError::NotUnicode(_)) => {
            crate::logging::debug("Ignoring non-Unicode JCODE_SERVERLESS_RUNTIME label");
            return None;
        }
    };
    let value = value.trim();
    (!value.is_empty()).then(|| {
        if value.to_ascii_lowercase().contains("serverless") {
            value.to_string()
        } else {
            format!("serverless · {value}")
        }
    })
}

impl Session {
    pub fn set_worker_model_approval(&mut self, approval: Option<WorkerModelApproval>) {
        self.worker_model_approval = approval.map(|selection| AuthorizedWorkerModel {
            worker_id: self.id.clone(),
            selection,
        });
    }

    pub fn is_worker_speed_approved(&self, speed: &StoredSpeedSelection) -> bool {
        self.worker_model_approval.as_ref().is_some_and(|approved| {
            approved.worker_id == self.id && approved.selection.speed.as_ref() == Some(speed)
        })
    }

    pub fn record_worker_standard_speed(&mut self, reason: &str) {
        if let Some(speed) = &mut self.worker_speed
            && speed.effective != jcode_message_types::SpeedMode::Standard
        {
            speed.effective = jcode_message_types::SpeedMode::Standard;
            speed.reason = Some(reason.into());
        }
    }

    pub fn is_worker_model_approved(
        &self,
        model: &str,
        provider: &str,
        effort: Option<&str>,
    ) -> bool {
        self.worker_model_approval.as_ref().is_some_and(|approved| {
            approved.worker_id == self.id
                && approved.selection.model == model
                && approved.selection.provider == provider
                && approved.selection.effort.as_deref() == effort
        })
    }

    fn session_from_startup_stub(stub: SessionStartupStub) -> Self {
        let mut session = Self::create_with_id(stub.id, stub.parent_id, stub.title);
        session.created_from_phone = stub.created_from_phone;
        session.custom_title = stub.custom_title;
        session.system_prompt = stub.system_prompt;
        session.pinned_skill = stub.pinned_skill;
        session.pinned_skills = stub.pinned_skills;
        session.pinned_skill_arguments = stub.pinned_skill_arguments;
        session.legacy_mode_prefix_len = stub.legacy_mode_prefix_len;
        session.tool_allowlist = stub.tool_allowlist;
        session.omitted_response_after = stub.omitted_response_after;
        session.created_at = stub.created_at;
        session.updated_at = stub.updated_at;
        session.compaction = stub.compaction;
        session.provider_session_id = stub.provider_session_id;
        session.provider_key = stub.provider_key;
        session.model = stub.model;
        session.route_api_method = stub.route_api_method;
        session.allow_account_failover = stub.allow_account_failover;
        session.allow_model_fallback = stub.allow_model_fallback;
        session.reasoning_effort = stub.reasoning_effort;
        session.speed_selection = stub.speed_selection;
        session.worker_speed = stub.worker_speed;
        session.is_swarm_worker = stub.is_swarm_worker;
        session.agent_started = stub.agent_started;
        session.worker_model_approval = stub.worker_model_approval;
        session.context_cap = stub.context_cap;
        session.compaction_threshold = stub.compaction_threshold;
        session.subagent_model = stub.subagent_model;
        session.routed_key_account = stub.routed_key_account;
        session.agent_model_overrides = stub.agent_model_overrides;
        session.agent_profile = stub.agent_profile;
        session.spawn_grant = stub.spawn_grant;
        session.worker_isolation = stub.worker_isolation;
        session.spawn_usage = stub.spawn_usage;
        session.improve_mode = stub.improve_mode;
        session.autoreview_enabled = stub.autoreview_enabled;
        session.autojudge_enabled = stub.autojudge_enabled;
        session.is_canary = stub.is_canary;
        session.testing_build = stub.testing_build;
        session.runtime = stub.runtime;
        session.working_dir = stub.working_dir;
        session.original_working_dir = stub.original_working_dir;
        session.short_name = stub.short_name;
        session.status = stub.status;
        session.last_pid = stub.last_pid;
        session.last_active_at = stub.last_active_at;
        session.is_debug = stub.is_debug;
        session.hidden = stub.hidden;
        session.side_question_message_start = stub.side_question_message_start;
        session.saved = stub.saved;
        session.save_label = stub.save_label;
        session.migration_epoch = stub.migration_epoch;
        session.messages.clear();
        session.env_snapshots.clear();
        session.memory_injections.clear();
        session.replay_events.clear();
        session.rebuild_memory_profile_cache();
        session.reset_persist_state(true);
        session.persist_state.transcript_stripped = true;
        session
    }

    fn session_from_remote_startup_snapshot(snapshot: RemoteStartupSessionSnapshot) -> Self {
        let mut session = Self::create_with_id(snapshot.id, snapshot.parent_id, snapshot.title);
        session.created_from_phone = snapshot.created_from_phone;
        session.custom_title = snapshot.custom_title;
        session.system_prompt = snapshot.system_prompt;
        session.pinned_skill = snapshot.pinned_skill;
        session.pinned_skills = snapshot.pinned_skills;
        session.pinned_skill_arguments = snapshot.pinned_skill_arguments;
        session.legacy_mode_prefix_len = snapshot.legacy_mode_prefix_len;
        session.tool_allowlist = snapshot.tool_allowlist;
        session.omitted_response_after = snapshot.omitted_response_after;
        session.created_at = snapshot.created_at;
        session.updated_at = snapshot.updated_at;
        session.messages = snapshot.messages;
        session.unknown_spend = snapshot.unknown_spend;
        session.compaction = snapshot.compaction;
        session.provider_session_id = snapshot.provider_session_id;
        session.provider_key = snapshot.provider_key;
        session.model = snapshot.model;
        session.route_api_method = snapshot.route_api_method;
        session.allow_account_failover = snapshot.allow_account_failover;
        session.allow_model_fallback = snapshot.allow_model_fallback;
        session.reasoning_effort = snapshot.reasoning_effort;
        session.speed_selection = snapshot.speed_selection;
        session.worker_speed = snapshot.worker_speed;
        session.is_swarm_worker = snapshot.is_swarm_worker;
        session.agent_started = snapshot.agent_started;
        session.worker_model_approval = snapshot.worker_model_approval;
        session.context_cap = snapshot.context_cap;
        session.compaction_threshold = snapshot.compaction_threshold;
        session.subagent_model = snapshot.subagent_model;
        session.routed_key_account = snapshot.routed_key_account;
        session.agent_model_overrides = snapshot.agent_model_overrides;
        session.agent_profile = snapshot.agent_profile;
        session.spawn_grant = snapshot.spawn_grant;
        session.worker_isolation = snapshot.worker_isolation;
        session.spawn_usage = snapshot.spawn_usage;
        session.improve_mode = snapshot.improve_mode;
        session.autoreview_enabled = snapshot.autoreview_enabled;
        session.autojudge_enabled = snapshot.autojudge_enabled;
        session.is_canary = snapshot.is_canary;
        session.testing_build = snapshot.testing_build;
        session.runtime = snapshot.runtime;
        session.working_dir = snapshot.working_dir;
        session.original_working_dir = snapshot.original_working_dir;
        session.short_name = snapshot.short_name;
        session.status = snapshot.status;
        session.last_pid = snapshot.last_pid;
        session.last_active_at = snapshot.last_active_at;
        session.is_debug = snapshot.is_debug;
        session.hidden = snapshot.hidden;
        session.side_question_message_start = snapshot.side_question_message_start;
        session.saved = snapshot.saved;
        session.save_label = snapshot.save_label;
        session.replay_events = snapshot.replay_events;
        session.env_snapshots.clear();
        session.memory_injections.clear();
        session.mark_memory_profile_dirty();
        session.reset_persist_state(true);
        session.reset_provider_messages_cache();
        session
    }

    pub fn debug_memory_profile(&self) -> serde_json::Value {
        let message_stats =
            summarize_message_content(self.messages.iter().map(|message| &*message.content));

        let session_message_json_bytes: usize =
            self.messages.iter().map(stored_message_json_bytes).sum();
        let provider_cache_stats = summarize_message_content(
            self.provider_messages_cache
                .iter()
                .map(|message| &*message.content),
        );
        let provider_messages_cache_json_bytes: usize = self
            .provider_messages_cache
            .iter()
            .map(Message::serialized_json_bytes)
            .sum();
        let provider_cache_shared_content_count = self
            .provider_messages_cache
            .iter()
            .zip(&self.messages)
            .filter(|(cached, source)| cached.content.shares_storage_with(&source.content))
            .count();
        let env_snapshots_json_bytes: usize =
            self.env_snapshots.iter().map(estimate_json_bytes).sum();
        let memory_injections_json_bytes: usize =
            self.memory_injections.iter().map(estimate_json_bytes).sum();
        let replay_events_json_bytes: usize =
            self.replay_events.iter().map(estimate_json_bytes).sum();
        let compaction_json_bytes = self
            .memory_profile_cache
            .compaction_json_bytes
            .bytes(self.compaction.as_ref());
        let compaction_summary_bytes = self
            .compaction
            .as_ref()
            .map(|c| c.summary_text.len())
            .unwrap_or(0);
        let compaction_encrypted_bytes = self
            .compaction
            .as_ref()
            .and_then(|c| c.openai_encrypted_content.as_ref())
            .map(|text| text.len())
            .unwrap_or(0);
        let metadata_payload_capacity = self
            .persist_state
            .last_meta
            .as_ref()
            .and_then(|meta| meta.compaction.as_ref())
            .filter(|stored| {
                !self
                    .compaction
                    .as_ref()
                    .is_some_and(|canonical| std::sync::Arc::ptr_eq(canonical, stored))
            })
            .map(|stored| {
                let encrypted_bytes = stored
                    .openai_encrypted_content
                    .as_ref()
                    .filter(|body| {
                        !self
                            .compaction
                            .as_ref()
                            .and_then(|canonical| canonical.openai_encrypted_content.as_ref())
                            .is_some_and(|canonical| std::sync::Arc::ptr_eq(canonical, body))
                    })
                    .map_or(0, |body| body.len());
                stored.summary_text.capacity() + encrypted_bytes
            })
            .unwrap_or(0);

        // Diagnostic-only traversal of both retained roots. One accounting pass
        // avoids charging shared canonical/provider payload allocations twice.
        let mut capacity = jcode_message_types::content_capacity::ContentCapacityAccounting::new();
        capacity.record_vec_allocation(&self.messages);
        capacity.record_vec_allocation(&self.provider_messages_cache);
        for message in &self.messages {
            capacity.record_shared(&message.content);
        }
        for message in &self.provider_messages_cache {
            capacity.record_shared(&message.content);
        }
        let capacity = capacity.finish();

        serde_json::json!({
            "session_id": self.id,
            "retained_transcript_capacity": {
                "scope": "canonical messages and provider message cache, shared backing counted once",
                "known_heap_bytes": capacity.known_heap_bytes(),
                "string_len_bytes": capacity.string_len_bytes,
                "string_capacity_bytes": capacity.string_capacity_bytes,
                "vec_capacity_bytes": capacity.vec_capacity_bytes,
                "shared_backings": capacity.shared_backings,
                "shared_references": capacity.shared_references,
                "json_object_entries": capacity.json_object_entries,
                "is_lower_bound": true,
                "excluded_overhead": "JSON map nodes/buckets, Arc headers, allocator metadata/rounding/fragmentation, and non-content message fields",
            },
            "messages": {
                "count": self.messages.len(),
                "json_bytes": session_message_json_bytes,
                "memory": message_stats.to_json(),
            },
            "compaction": {
                "present": self.compaction.is_some(),
                "covers_up_to_turn": self
                    .compaction
                    .as_ref()
                    .map(|c| c.covers_up_to_turn)
                    .unwrap_or(0),
                "original_turn_count": self
                    .compaction
                    .as_ref()
                    .map(|c| c.original_turn_count)
                    .unwrap_or(0),
                "compacted_count": self
                    .compaction
                    .as_ref()
                    .map(|c| c.compacted_count)
                    .unwrap_or(0),
                "json_bytes": compaction_json_bytes,
                "summary_text_bytes": compaction_summary_bytes,
                "retained_payload_capacity_bytes": self.compaction.as_ref().map(|c| {
                    c.summary_text.capacity() + c.openai_encrypted_content.as_ref().map_or(0, |body| body.len())
                }).unwrap_or(0),
                "persisted_metadata_payload_capacity_bytes": metadata_payload_capacity,
                "encrypted_content_bytes": compaction_encrypted_bytes,
            },
            "env_snapshots": {
                "count": self.env_snapshots.len(),
                "json_bytes": env_snapshots_json_bytes,
            },
            "memory_injections": {
                "count": self.memory_injections.len(),
                "json_bytes": memory_injections_json_bytes,
            },
            "replay_events": {
                "count": self.replay_events.len(),
                "json_bytes": replay_events_json_bytes,
            },
            "provider_messages_cache": {
                "count": self.provider_messages_cache.len(),
                "source_len": self.provider_messages_cache_len,
                "mode": self.provider_messages_cache_mode.label(),
                "json_bytes": provider_messages_cache_json_bytes,
                "content_shared_with_source_count": provider_cache_shared_content_count,
                "memory": provider_cache_stats.to_json(),
            },
            "totals": {
                "payload_text_bytes": message_stats.payload_text_bytes(),
                "json_bytes": session_message_json_bytes
                    + provider_messages_cache_json_bytes
                    + env_snapshots_json_bytes
                    + memory_injections_json_bytes
                    + replay_events_json_bytes
                    + compaction_json_bytes,
                "canonical_transcript_json_bytes": session_message_json_bytes,
                "provider_cache_json_bytes": provider_messages_cache_json_bytes,
                "canonical_tool_result_bytes": message_stats.tool_result_bytes,
                "provider_cache_tool_result_bytes": provider_cache_stats.tool_result_bytes,
                "canonical_large_blob_bytes": message_stats.large_block_bytes,
                "provider_cache_large_blob_bytes": provider_cache_stats.large_block_bytes,
            }
        })
    }

    /// Models that only mean "not resolved yet". Persisting one makes the
    /// session resume on a placeholder name (unroutable, and shown as
    /// "unknown" in swarm/session lists), so they are dropped instead.
    pub fn is_placeholder_model(model: &str) -> bool {
        let model = model.trim();
        model.is_empty() || model.eq_ignore_ascii_case("unknown")
    }

    /// Drop a placeholder model so an attach re-resolves it from the provider
    /// instead of resuming as "unknown".
    ///
    /// Route metadata only falls with the placeholder when it merely named the
    /// provider (`claude-oauth`, `openai-api`). A route that names an observed
    /// account (`openai-oauth@work`) is a fact about the session's account, not
    /// about the model, so it survives: dropping it would make a resumed
    /// session forget which account it was bound to and route elsewhere.
    pub fn normalize_placeholder_model(&mut self) {
        if self
            .model
            .as_deref()
            .is_some_and(Self::is_placeholder_model)
        {
            let observed_account = self
                .route_api_method
                .as_deref()
                .and_then(jcode_provider_core::oauth_account_label)
                .is_some();
            self.model = None;
            if !observed_account {
                self.provider_key = None;
                self.route_api_method = None;
            }
        }
    }

    pub fn has_serverless_route(&self) -> bool {
        self.provider_key.as_deref() == Some("serverless")
            || self
                .runtime
                .as_deref()
                .is_some_and(|runtime| runtime.to_ascii_lowercase().contains("serverless"))
    }

    /// An idle relay can outlive its window. A later checkpoint or journal
    /// append belongs to another writer, not to this copy's shutdown path.
    pub fn relay_storage_changed(&self) -> bool {
        self.persist_state
            .relay_version
            .is_some_and(|saved| prewarm_store::fingerprint(&self.id) != Some(saved))
    }

    fn reset_provider_messages_cache(&mut self) {
        self.provider_messages_cache.clear();
        self.provider_message_prefix_hashes_cache.clear();
        self.provider_messages_cache_len = 0;
        self.provider_messages_cache_mode = PersistVectorMode::Full;
        self.memory_profile_cache.provider_cache_count = 0;
        self.memory_profile_cache.provider_cache_json_bytes = 0;
        self.memory_profile_cache.provider_cache_stats = ContentBlockMemoryStats::default();
    }

    /// Drop the derived provider-facing transcript once the current request has
    /// copied the messages it needs. The canonical [`StoredMessage`] history is
    /// still retained, so this cache can be rebuilt on the next provider call.
    ///
    /// Long-running server sessions otherwise keep two fully owned transcript
    /// copies while waiting on the network. Tool results and reasoning payloads
    /// can make that duplicate tens of MiB per active session.
    pub fn release_provider_messages_cache(&mut self) {
        self.provider_messages_cache = Vec::new();
        self.provider_message_prefix_hashes_cache = Vec::new();
        self.provider_messages_cache_len = 0;
        self.provider_messages_cache_mode = PersistVectorMode::Full;
        self.memory_profile_cache.provider_cache_count = 0;
        self.memory_profile_cache.provider_cache_json_bytes = 0;
        self.memory_profile_cache.provider_cache_stats = ContentBlockMemoryStats::default();
    }

    fn push_provider_message_cache_entry(&mut self, message: Message) {
        let message_hash = crate::message::stable_message_hash(&message);
        let prefix_hash = self
            .provider_message_prefix_hashes_cache
            .last()
            .copied()
            .map(|prev| crate::message::extend_stable_hash(prev, message_hash))
            .unwrap_or(message_hash);
        self.memory_profile_cache.provider_cache_count += 1;
        self.memory_profile_cache.provider_cache_json_bytes += message.serialized_json_bytes();
        self.memory_profile_cache
            .provider_cache_stats
            .merge_from(&summarize_blocks(&message.content));
        self.provider_messages_cache.push(message);
        self.provider_message_prefix_hashes_cache.push(prefix_hash);
    }

    fn mark_memory_profile_dirty(&mut self) {
        self.memory_profile_dirty = true;
    }

    fn rebuild_memory_profile_cache(&mut self) {
        let message_stats =
            summarize_message_content(self.messages.iter().map(|message| &*message.content));
        let provider_cache_stats = summarize_message_content(
            self.provider_messages_cache
                .iter()
                .map(|message| &*message.content),
        );

        self.memory_profile_cache = SessionMemoryProfileCache {
            compaction_json_bytes: self.memory_profile_cache.compaction_json_bytes.clone(),
            messages_count: self.messages.len(),
            messages_json_bytes: self.messages.iter().map(stored_message_json_bytes).sum(),
            message_stats,
            env_snapshots_count: self.env_snapshots.len(),
            env_snapshots_json_bytes: self.env_snapshots.iter().map(estimate_json_bytes).sum(),
            memory_injections_count: self.memory_injections.len(),
            memory_injections_json_bytes: self
                .memory_injections
                .iter()
                .map(estimate_json_bytes)
                .sum(),
            replay_events_count: self.replay_events.len(),
            replay_events_json_bytes: self.replay_events.iter().map(estimate_json_bytes).sum(),
            provider_cache_count: self.provider_messages_cache.len(),
            provider_cache_json_bytes: self
                .provider_messages_cache
                .iter()
                .map(Message::serialized_json_bytes)
                .sum(),
            provider_cache_stats,
        };
        self.memory_profile_dirty = false;
    }

    fn ensure_memory_profile_cache(&mut self) {
        if self.memory_profile_dirty {
            self.rebuild_memory_profile_cache();
        }
    }

    pub fn memory_profile_snapshot(&mut self) -> SessionMemoryProfileSnapshot {
        self.ensure_memory_profile_cache();
        let compaction_json_bytes = self
            .memory_profile_cache
            .compaction_json_bytes
            .bytes(self.compaction.as_ref());

        SessionMemoryProfileSnapshot {
            message_count: self.memory_profile_cache.messages_count,
            provider_cache_message_count: self.memory_profile_cache.provider_cache_count,
            env_snapshot_count: self.memory_profile_cache.env_snapshots_count,
            memory_injection_count: self.memory_profile_cache.memory_injections_count,
            replay_event_count: self.memory_profile_cache.replay_events_count,
            payload_text_bytes: self.memory_profile_cache.message_stats.payload_text_bytes(),
            total_json_bytes: self.memory_profile_cache.messages_json_bytes
                + self.memory_profile_cache.provider_cache_json_bytes
                + self.memory_profile_cache.env_snapshots_json_bytes
                + self.memory_profile_cache.memory_injections_json_bytes
                + self.memory_profile_cache.replay_events_json_bytes
                + compaction_json_bytes,
            provider_cache_json_bytes: self.memory_profile_cache.provider_cache_json_bytes,
            canonical_tool_result_bytes: self.memory_profile_cache.message_stats.tool_result_bytes,
            provider_cache_tool_result_bytes: self
                .memory_profile_cache
                .provider_cache_stats
                .tool_result_bytes,
            canonical_large_blob_bytes: self.memory_profile_cache.message_stats.large_block_bytes,
            provider_cache_large_blob_bytes: self
                .memory_profile_cache
                .provider_cache_stats
                .large_block_bytes,
        }
    }

    fn mark_messages_append_dirty(&mut self) {
        if self.persist_state.messages_mode != PersistVectorMode::Full {
            self.persist_state.messages_mode = PersistVectorMode::Append;
        }
        if self.provider_messages_cache_mode != PersistVectorMode::Full {
            self.provider_messages_cache_mode = PersistVectorMode::Append;
        }
    }

    fn mark_messages_full_dirty(&mut self) {
        self.persist_state.messages_mode = PersistVectorMode::Full;
        self.provider_messages_cache_mode = PersistVectorMode::Full;
    }

    fn mark_env_snapshots_append_dirty(&mut self) {
        if self.persist_state.env_snapshots_mode != PersistVectorMode::Full {
            self.persist_state.env_snapshots_mode = PersistVectorMode::Append;
        }
    }

    fn mark_memory_injections_append_dirty(&mut self) {
        if self.persist_state.memory_injections_mode != PersistVectorMode::Full {
            self.persist_state.memory_injections_mode = PersistVectorMode::Append;
        }
    }

    fn mark_replay_events_append_dirty(&mut self) {
        if self.persist_state.replay_events_mode != PersistVectorMode::Full {
            self.persist_state.replay_events_mode = PersistVectorMode::Append;
        }
    }

    pub fn create_with_id(
        session_id: String,
        parent_id: Option<String>,
        title: Option<String>,
    ) -> Self {
        let short_name = extract_session_name(&session_id).map(|s| s.to_string());
        Self::create_named(session_id, parent_id, title, short_name)
    }

    fn create_named(
        session_id: String,
        parent_id: Option<String>,
        title: Option<String>,
        short_name: Option<String>,
    ) -> Self {
        let now = Utc::now();
        let is_debug = default_is_test_session();
        let mut session = Self {
            id: session_id,
            created_from_phone: false,
            parent_id,
            title,
            custom_title: None,
            created_at: now,
            updated_at: now,
            messages: Vec::new(),
            system_prompt: None,
            pinned_skill: None,
            pinned_skills: Vec::new(),
            pinned_skill_arguments: Default::default(),
            legacy_mode_prefix_len: None,
            tool_allowlist: None,
            model_usage_turn_id: None,
            unknown_spend: Default::default(),
            omitted_response_after: BTreeSet::new(),
            compaction: None,
            provider_session_id: None,
            provider_key: None,
            model: None,
            route_api_method: None,
            allow_account_failover: false,
            allow_model_fallback: false,
            reasoning_effort: None,
            speed_selection: None,
            worker_speed: None,
            is_swarm_worker: false,
            agent_started: false,
            worker_model_approval: None,
            context_cap: None,
            compaction_threshold: None,
            subagent_model: None,
            routed_key_account: None,
            agent_model_overrides: AgentModelOverrides::new(),
            agent_profile: None,
            spawn_grant: None,
            worker_isolation: Default::default(),
            spawn_usage: Default::default(),
            improve_mode: None,
            autoreview_enabled: None,
            autojudge_enabled: None,
            is_canary: false,
            testing_build: None,
            runtime: current_runtime_label(),
            working_dir: current_working_dir_string(),
            original_working_dir: None,
            short_name,
            status: SessionStatus::Active,
            last_pid: Some(std::process::id()),
            last_active_at: Some(now),
            last_provider_request_at: None,
            last_provider_cache_domain: None,
            last_cache_expiry_compaction_for: None,
            is_debug,
            hidden: false,
            side_question_message_start: None,
            saved: false,
            save_label: None,
            env_snapshots: Vec::new(),
            memory_injections: Vec::new(),
            replay_events: Vec::new(),
            migration_epoch: 0,
            ephemeral: false,
            persist_state: SessionPersistState::default(),
            externally_stored: false,
            provider_messages_cache: Vec::new(),
            provider_message_prefix_hashes_cache: Vec::new(),
            provider_messages_cache_len: 0,
            provider_messages_cache_mode: PersistVectorMode::Full,
            memory_profile_cache: SessionMemoryProfileCache::default(),
            memory_profile_dirty: false,
        };
        session.reset_persist_state(false);
        session
    }

    pub fn create(parent_id: Option<String>, title: Option<String>) -> Self {
        // Keep memorable identities distinct across all currently active
        // sessions. This naturally covers swarm members and survives a server
        // reload because active PID markers retain their encoded short names.
        let used_names = active_session_ids()
            .into_iter()
            .filter_map(|session_id| extract_session_name(&session_id).map(str::to_string))
            .collect::<HashSet<_>>();
        let (id, short_name) = new_memorable_session_id_avoiding(&used_names);
        Self::create_named(id, parent_id, title, Some(short_name))
    }

    /// The authenticated gateway owns snapshots and lifecycle, including after
    /// restoring a continuation. Do not write a second host-local transcript.
    pub fn use_external_store(&mut self) {
        self.externally_stored = true;
        self.working_dir = None;
        self.original_working_dir = None;
    }

    /// Mark this session as a debug/test session
    pub fn set_debug(&mut self, is_debug: bool) {
        self.is_debug = is_debug;
        // Debug status can change after activation (e.g. debug-socket created
        // sessions); keep presence UIs in sync when we are the active owner.
        if self.status == SessionStatus::Active && !self.externally_stored {
            self.sync_internal_presence_flag();
        }
    }

    /// Save/bookmark this session with an optional label.
    ///
    /// A label is the name the user chose for the session, so it also becomes
    /// the session's display title everywhere sessions are listed.
    pub fn mark_saved(&mut self, label: Option<String>) {
        self.saved = true;
        let label = label.and_then(|label| {
            let label = label.trim();
            (!label.is_empty()).then(|| label.to_string())
        });
        if let Some(label) = label {
            self.custom_title = Some(label.clone());
            self.save_label = Some(label);
            self.updated_at = Utc::now();
        }
    }

    /// Remove the saved/bookmark status
    pub fn unmark_saved(&mut self) {
        self.saved = false;
        self.save_label = None;
    }

    /// Set or clear the user-provided display title.
    ///
    /// This intentionally does not change the immutable session id, memorable
    /// short name, generated title, provider session id, or saved/bookmark label.
    pub fn rename_title(&mut self, title: Option<String>) {
        self.custom_title = title.and_then(|title| {
            let title = title.trim();
            (!title.is_empty()).then(|| title.to_string())
        });
        self.updated_at = Utc::now();
    }

    /// Get the title users should see for this session: custom rename first,
    /// then the generated/imported title, if one exists.
    pub fn display_title(&self) -> Option<&str> {
        fn non_empty_trimmed(title: Option<&str>) -> Option<&str> {
            title.map(str::trim).filter(|title| !title.is_empty())
        }

        non_empty_trimmed(self.custom_title.as_deref())
            .or_else(|| {
                // Bookmarks labelled before labels doubled as titles.
                self.saved
                    .then(|| non_empty_trimmed(self.save_label.as_deref()))
                    .flatten()
            })
            .or_else(|| non_empty_trimmed(self.title.as_deref()))
    }

    /// Get a visible label for title-oriented surfaces, falling back to the
    /// memorable session name when there is no generated or custom title.
    pub fn display_title_or_name(&self) -> &str {
        self.display_title().unwrap_or_else(|| self.display_name())
    }

    /// Record an environment snapshot for post-mortem debugging
    pub fn record_env_snapshot(&mut self, snapshot: EnvSnapshot) {
        self.memory_profile_cache.env_snapshots_count += 1;
        self.memory_profile_cache.env_snapshots_json_bytes += estimate_json_bytes(&snapshot);
        self.env_snapshots.push(snapshot);
        // Trimming here would force a full snapshot rewrite (seconds on large
        // transcripts) on every resume. Append instead and trim only when a
        // checkpoint rewrites the snapshot anyway (see `trim_env_snapshots`).
        self.mark_env_snapshots_append_dirty();
    }

    /// Drop all but the newest `MAX_ENV_SNAPSHOTS`. Only call right before a
    /// full snapshot write, because it shrinks an append-tracked vector.
    pub(crate) fn trim_env_snapshots(&mut self) {
        if self.env_snapshots.len() > MAX_ENV_SNAPSHOTS {
            let excess = self.env_snapshots.len() - MAX_ENV_SNAPSHOTS;
            self.env_snapshots.drain(0..excess);
            self.mark_memory_profile_dirty();
        }
    }

    /// Get the display name for this session (short memorable name if available)
    pub fn display_name(&self) -> &str {
        self.short_name
            .as_deref()
            .or_else(|| extract_session_name(&self.id))
            .unwrap_or(&self.id)
    }

    /// Mark this session as a canary tester
    pub fn set_canary(&mut self, build_hash: &str) {
        self.is_canary = true;
        self.testing_build = Some(build_hash.to_string());
    }

    /// Clear canary status
    pub fn clear_canary(&mut self) {
        self.is_canary = false;
        self.testing_build = None;
    }

    /// Set the session status
    pub fn set_status(&mut self, status: SessionStatus) {
        self.status = status;
    }

    /// Detect if an active session likely crashed (process no longer running)
    /// Returns true if status was updated.
    pub fn detect_crash(&mut self) -> bool {
        if self.status != SessionStatus::Active {
            return false;
        }

        if let Some(pid) = self.last_pid {
            if !crash::is_pid_running(pid) {
                self.mark_crashed(Some(format!(
                    "Process {} exited unexpectedly (no shutdown signal captured)",
                    pid
                )));
                return true;
            }
        } else {
            // No PID info (older sessions): fall back to age heuristic
            let age = Utc::now().signed_duration_since(self.updated_at);
            if age.num_seconds() > 120 {
                self.mark_crashed(Some(
                    "Stale active session (possible abrupt termination)".to_string(),
                ));
                return true;
            }
        }

        false
    }

    /// Check if this session is working on the jcode repository
    pub fn is_self_dev(&self) -> bool {
        if let Some(ref dir) = self.working_dir {
            // Check if working dir contains jcode source
            let path = std::path::Path::new(dir);
            path.join("Cargo.toml").exists()
                && path.join("src/main.rs").exists()
                && std::fs::read_to_string(path.join("Cargo.toml"))
                    .map(|s| s.contains("name = \"jcode\""))
                    .unwrap_or(false)
        } else {
            false
        }
    }

    pub fn redacted_for_export(&self) -> Self {
        let mut redacted = self.clone();
        if let Some(title) = redacted.title.as_mut() {
            *title = crate::message::redact_secrets(title);
        }
        if let Some(title) = redacted.custom_title.as_mut() {
            *title = crate::message::redact_secrets(title);
        }
        if let Some(compaction) = redacted.compaction.as_mut() {
            let compaction = std::sync::Arc::make_mut(compaction);
            compaction.summary_text = crate::message::redact_secrets(&compaction.summary_text);
        }
        for msg in &mut redacted.messages {
            redaction::redact_shared_content(&mut msg.content);
            // Shared copies keep the redacted text, not private display data.
            msg.ask = None;
            msg.memory = None;
            if let Some(summary) = msg.codemode.as_mut() {
                summary.report_body_bytes = None;
                for call in &mut summary.calls {
                    call.preview = None;
                }
            }
        }
        for injection in &mut redacted.memory_injections {
            injection.items.clear();
            injection.summary = crate::message::redact_secrets(&injection.summary);
            injection.content = crate::message::redact_secrets(&injection.content);
        }
        for event in &mut redacted.replay_events {
            match &mut event.kind {
                StoredReplayEventKind::DisplayMessage { title, content, .. } => {
                    if let Some(title) = title.as_mut() {
                        *title = crate::message::redact_secrets(title);
                    }
                    *content = crate::message::redact_secrets(content);
                }
                StoredReplayEventKind::SwarmStatus { members } => {
                    for member in members {
                        if let Some(detail) = member.detail.as_mut() {
                            *detail = crate::message::redact_secrets(detail);
                        }
                    }
                }
                StoredReplayEventKind::SwarmPlan { items, reason, .. } => {
                    if let Some(reason) = reason.as_mut() {
                        *reason = crate::message::redact_secrets(reason);
                    }
                    for item in items {
                        item.content = crate::message::redact_secrets(&item.content);
                    }
                }
                StoredReplayEventKind::Compaction { summary, .. } => {
                    // A folded conversation summary can quote anything the user
                    // pasted earlier, including credentials.
                    if let Some(summary) = summary.as_mut() {
                        *summary = crate::message::redact_secrets(summary);
                    }
                }
                StoredReplayEventKind::Unknown => {}
            }
        }
        redacted
    }

    pub fn record_unknown_spend(
        &mut self,
        reason: jcode_session_types::UnknownSpendReason,
        estimated_input_tokens: u64,
    ) {
        self.unknown_spend.record(reason, estimated_input_tokens);
        self.updated_at = Utc::now();
    }

    pub fn unknown_spend_totals(&self) -> jcode_session_types::UnknownSpendTotals {
        self.unknown_spend
    }

    /// Provider-reported prompt occupancy of the transcript the next request
    /// will carry.
    ///
    /// A client that attaches after a daemon restart has no live usage report
    /// yet, so the server replays this figure instead of leaving the context
    /// meter blank until the next turn. Only a report recorded after the newest
    /// compaction describes the active prompt: the messages a compaction keeps
    /// verbatim still carry the usage of the pre-compaction prompt. When the
    /// compaction is newer, its post-token estimate is the honest figure, and
    /// it is the same one its transcript divider shows.
    pub fn context_occupancy_tokens(&self) -> Option<u64> {
        let newest_report = self.messages.iter().rev().find_map(|message| {
            let prompt_tokens = message.token_usage.as_ref()?.prompt_tokens?;
            Some((message.timestamp, prompt_tokens))
        });
        let newest_compaction =
            self.replay_events
                .iter()
                .rev()
                .find_map(|event| match &event.kind {
                    StoredReplayEventKind::Compaction { post_tokens, .. } => {
                        Some((event.timestamp, *post_tokens))
                    }
                    _ => None,
                });
        match (newest_report, newest_compaction) {
            (Some((reported_at, prompt_tokens)), Some((compacted_at, post_tokens)))
                if !reported_at.is_some_and(|reported_at| reported_at > compacted_at) =>
            {
                post_tokens.or(Some(prompt_tokens))
            }
            (Some((_, prompt_tokens)), _) => Some(prompt_tokens),
            (None, Some((_, post_tokens))) => post_tokens,
            (None, None) => None,
        }
    }

    pub fn add_message(
        &mut self,
        role: Role,
        content: impl Into<crate::message::SharedContent>,
    ) -> String {
        self.add_message_ext_with_display_role(role, content, None, None, None)
    }

    pub fn add_message_with_duration(
        &mut self,
        role: Role,
        content: impl Into<crate::message::SharedContent>,
        tool_duration_ms: Option<u64>,
    ) -> String {
        self.add_message_ext_with_display_role(role, content, tool_duration_ms, None, None)
    }

    pub fn add_message_with_display_role(
        &mut self,
        role: Role,
        content: impl Into<crate::message::SharedContent>,
        display_role: Option<StoredDisplayRole>,
    ) -> String {
        self.add_message_ext_with_display_role(role, content, None, None, display_role)
    }

    pub fn add_message_ext(
        &mut self,
        role: Role,
        content: impl Into<crate::message::SharedContent>,
        tool_duration_ms: Option<u64>,
        token_usage: Option<StoredTokenUsage>,
    ) -> String {
        self.add_message_ext_with_display_role(role, content, tool_duration_ms, token_usage, None)
    }

    pub fn add_message_ext_with_display_role(
        &mut self,
        role: Role,
        content: impl Into<crate::message::SharedContent>,
        tool_duration_ms: Option<u64>,
        token_usage: Option<StoredTokenUsage>,
        display_role: Option<StoredDisplayRole>,
    ) -> String {
        self.push_message(
            role,
            content,
            MessageMeta {
                tool_duration_ms,
                token_usage,
                display_role,
                ..MessageMeta::default()
            },
        )
    }

    /// Append the record of an ask an attached client opened and a person
    /// answered: a context message the model reads (labelled with its
    /// origin), rendered as a decision row and never as the user's prompt.
    pub fn add_client_ask_record(&mut self, record: jcode_session_types::AskRecord) -> String {
        let text = record.model_text();
        self.push_message(
            Role::User,
            vec![ContentBlock::Text {
                text,
                cache_control: None,
            }],
            MessageMeta {
                display_role: Some(StoredDisplayRole::System),
                ask: Some(Box::new(record)),
                ..MessageMeta::default()
            },
        )
    }

    pub fn add_tool_result(
        &mut self,
        content: impl Into<crate::message::SharedContent>,
        duration_ms: u64,
        codemode: Option<Box<jcode_session_types::CodemodeSummary>>,
        ask: Option<Box<jcode_session_types::AskRecord>>,
        memory: Option<Box<jcode_session_types::MemoryDisplay>>,
    ) -> String {
        self.push_message(
            Role::User,
            content,
            MessageMeta {
                tool_duration_ms: Some(duration_ms),
                codemode,
                ask,
                memory,
                ..MessageMeta::default()
            },
        )
    }

    fn push_message(
        &mut self,
        role: Role,
        content: impl Into<crate::message::SharedContent>,
        meta: MessageMeta,
    ) -> String {
        let MessageMeta {
            tool_duration_ms,
            token_usage,
            display_role,
            codemode,
            ask,
            memory,
        } = meta;
        let id = new_id("message");
        let message = StoredMessage {
            attachment_data: None,
            id: id.clone(),
            role,
            content: content.into(),
            display_role,
            author: None,
            timestamp: Some(Utc::now()),
            tool_duration_ms,
            token_usage,
            codemode,
            ask,
            memory,
        };
        if Self::mode_notice(&message).is_some() {
            self.legacy_mode_prefix_len =
                Some(self.legacy_mode_prefix_len().min(self.messages.len()));
        }
        self.append_stored_message(message);
        id
    }

    pub fn append_stored_message(&mut self, mut message: StoredMessage) {
        // Persist the model-visible identity once, so all later provider views
        // can share the same image buffers with the transcript.
        images::annotate_message(&self.id, &mut message);
        self.memory_profile_cache.messages_count += 1;
        self.memory_profile_cache.messages_json_bytes += stored_message_json_bytes(&message);
        self.memory_profile_cache
            .message_stats
            .merge_from(&summarize_blocks(&message.content));
        self.adopt_prompt_title(&message);
        self.messages.push(message);
        self.mark_messages_append_dirty();
    }

    pub fn set_last_message_author(&mut self, author: Option<jcode_session_types::MessageAuthor>) {
        let Some(message) = self.messages.last_mut() else {
            return;
        };
        if message.author == author {
            return;
        }
        message.author = author;
        self.mark_memory_profile_dirty();
        let index = self.messages.len() - 1;
        if index < self.persist_state.messages_len {
            self.persist_state.messages_mode = PersistVectorMode::Full;
        }
        if index < self.provider_messages_cache_len {
            self.provider_messages_cache_mode = PersistVectorMode::Full;
        }
    }

    pub fn set_last_message_attachments(
        &mut self,
        attachments: jcode_session_types::MessageAttachments,
    ) {
        if let Some(message) = self.messages.last_mut() {
            message.attachment_data = Some(attachments);
            self.mark_memory_profile_dirty();
            self.mark_messages_full_dirty();
        }
    }

    pub(super) fn migrate_image_markers(&mut self) {
        let mut changed = false;
        for message in &mut self.messages {
            changed |= images::annotate_message(&self.id, message);
        }
        if changed {
            self.mark_memory_profile_dirty();
            self.mark_messages_full_dirty();
        }
    }

    /// Assign the queued delivery identity while keeping image markers consistent.
    pub fn rename_last_message(&mut self, id: String) {
        let Some(message) = self.messages.last_mut() else {
            return;
        };
        let image_count = message
            .content
            .iter()
            .filter(|block| matches!(block, ContentBlock::Image { .. }))
            .count();
        let replacements: Vec<_> = (0..image_count)
            .map(|ordinal| {
                (
                    format!("[#{}]", images::image_id(&self.id, &message.id, ordinal)),
                    format!("[#{}]", images::image_id(&self.id, &id, ordinal)),
                )
            })
            .collect();
        for block in &mut message.content {
            let text = match block {
                ContentBlock::Text { text, .. } => text,
                ContentBlock::ToolResult { content, .. } => content,
                _ => continue,
            };
            for (old, new) in &replacements {
                if text.contains(old) {
                    *text = text.replace(old, new);
                }
            }
        }
        message.id = id;
        self.mark_memory_profile_dirty();
        self.mark_messages_full_dirty();
    }

    /// Replace inline screenshots from older tool results with short text
    /// markers once they exceed the tool image budget, so computer-use and
    /// browser sessions do not grow the transcript without bound (#1680). The
    /// newest screenshots keep their data and are still sent to the provider.
    /// Returns the number of images replaced.
    pub fn decay_old_tool_images(&mut self) -> usize {
        let stripped = image_archive::archive_and_decay(self);
        if stripped > 0 {
            self.mark_memory_profile_dirty();
            self.mark_messages_full_dirty();
        }
        stripped
    }

    /// Name an untitled session after its first real user prompt so lists show
    /// something recognizable instead of a generic placeholder. Renames,
    /// bookmark labels, and todo goals still take precedence at display time.
    fn adopt_prompt_title(&mut self, message: &StoredMessage) {
        if self.title.is_some()
            || message.role != Role::User
            || !is_visible_conversation_message(message)
        {
            return;
        }
        self.title = message.content.iter().find_map(|block| match block {
            ContentBlock::Text { text, .. } => prompt_title(text),
            _ => None,
        });
    }

    /// Give sessions recorded before prompt titles existed the same fallback.
    pub(crate) fn backfill_prompt_title(&mut self) {
        if self.title.is_some() {
            return;
        }
        let first_prompt = self
            .messages
            .iter()
            .find(|message| message.role == Role::User && is_visible_conversation_message(message))
            .cloned();
        if let Some(message) = first_prompt {
            self.adopt_prompt_title(&message);
        }
    }

    pub fn insert_message(&mut self, index: usize, mut message: StoredMessage) {
        images::annotate_message(&self.id, &mut message);
        self.messages.insert(index, message);
        self.mark_memory_profile_dirty();
        self.mark_messages_full_dirty();
    }

    pub fn replace_messages(&mut self, messages: Vec<StoredMessage>) {
        self.messages = messages;
        self.migrate_image_markers();
        self.mark_memory_profile_dirty();
        self.mark_messages_full_dirty();
    }

    /// Copy the live transcript into a child, not the parent's rewind-only gaps.
    pub fn inherit_history(&mut self, parent: &Self) {
        self.copy_inherited_transcript(parent);
        self.compaction = parent.compaction.clone();
    }

    /// Recovery assigns a fresh ID, so move the gap with the surviving row.
    pub fn add_recovered_message(&mut self, source: &Self, msg: StoredMessage) {
        let id = self.add_message_ext(msg.role, msg.content, msg.tool_duration_ms, msg.token_usage);
        if source.has_omitted_response_after(&msg.id) {
            self.omitted_response_after.insert(id);
        }
    }

    pub fn truncate_messages(&mut self, len: usize) {
        if len < self.messages.len() {
            self.messages.truncate(len);
            self.mark_memory_profile_dirty();
            self.mark_messages_full_dirty();
        }
    }

    /// Drop oversized inline images from the stored transcript, oldest-first,
    /// until the total remaining base64 image payload fits within
    /// `target_total_chars`. Used to recover from provider HTTP 413
    /// "request too large" errors, which are driven by base64 image payload size
    /// rather than the token context window.
    ///
    /// Mutates and persists the authoritative transcript (replacing each dropped
    /// image with a short text marker) and invalidates the provider-message
    /// cache so the next API call reflects the reduced payload. Returns the
    /// number of images that were stripped.
    pub fn strip_oversized_images(&mut self, target_total_chars: usize) -> usize {
        let stripped = image_archive::archive_to_budget(self, target_total_chars);
        if stripped > 0 {
            self.mark_memory_profile_dirty();
            self.mark_messages_full_dirty();
        }
        stripped
    }

    pub fn visible_conversation_message_count(&self) -> usize {
        self.messages
            .iter()
            .filter(|message| is_visible_conversation_message(message))
            .count()
    }

    pub fn visible_conversation_messages(&self) -> Vec<&StoredMessage> {
        self.messages
            .iter()
            .filter(|message| is_visible_conversation_message(message))
            .collect()
    }

    pub fn stored_len_for_visible_conversation_message(
        &self,
        visible_index: usize,
    ) -> Option<usize> {
        if visible_index == 0 {
            return None;
        }

        let mut count = 0usize;
        for (stored_index, message) in self.messages.iter().enumerate() {
            if is_visible_conversation_message(message) {
                count += 1;
                if count == visible_index {
                    return Some(stored_index + 1);
                }
            }
        }
        None
    }

    /// Stored-message indices of the rewind targets shown in the TUI's
    /// numbered `/rewind` list, in display order.
    ///
    /// The TUI numbers user/assistant *transcript entries* (what the user
    /// actually sees), not raw stored messages. Stored tool-result messages
    /// and tool-call-only assistant messages render as tool cards or nothing,
    /// so counting raw stored messages diverges wildly from the on-screen
    /// numbering in tool-heavy sessions (issue #432). Deriving targets from
    /// the same rendering used for the transcript keeps `/rewind N` aligned
    /// with the numbers `/rewind` prints.
    ///
    /// A single stored message can produce multiple transcript entries (text
    /// split around a tool result); each entry keeps its own number and maps
    /// to the same stored index so numbering matches the visible list exactly.
    pub fn rewind_target_stored_indices(&self) -> Vec<usize> {
        render_messages(self)
            .into_iter()
            .filter(|message| matches!(message.role.as_str(), "user" | "assistant"))
            .filter_map(|message| message.stored_index)
            .collect()
    }

    /// Number of `/rewind` targets (see [`Self::rewind_target_stored_indices`]).
    pub fn rewind_target_count(&self) -> usize {
        self.rewind_target_stored_indices().len()
    }

    pub fn injected_memory_ids(&self) -> Vec<String> {
        let mut ids = HashSet::new();
        for injection in &self.memory_injections {
            ids.extend(injection.memory_ids.iter().cloned());
        }
        ids.into_iter().collect()
    }

    pub fn record_replay_display_message(
        &mut self,
        role: impl Into<String>,
        title: Option<String>,
        content: impl Into<String>,
    ) {
        let event = StoredReplayEvent {
            timestamp: Utc::now(),
            kind: StoredReplayEventKind::DisplayMessage {
                role: role.into(),
                title,
                content: content.into(),
            },
        };
        self.memory_profile_cache.replay_events_count += 1;
        self.memory_profile_cache.replay_events_json_bytes += estimate_json_bytes(&event);
        self.replay_events.push(event);
        self.mark_replay_events_append_dirty();
    }

    /// Record a completed compaction in the persisted replay log.
    ///
    /// This is what makes the transcript divider survive reloads and reach
    /// every client: the row is derived from the stored session, not from a
    /// transient event a single connection happened to witness.
    pub fn record_compaction_event(
        &mut self,
        event: &jcode_compaction_core::CompactionEvent,
        method: Option<&str>,
        summary: Option<&str>,
    ) {
        let summary = summary
            .map(str::trim)
            .filter(|summary| !summary.is_empty())
            .map(|summary| crate::util::truncate_str(summary, 20_000).to_string());
        let kind = StoredReplayEventKind::Compaction {
            method: method.map(str::to_string),
            trigger: Some(event.trigger.clone()),
            pre_tokens: event.pre_tokens,
            post_tokens: event.post_tokens,
            duration_ms: event.duration_ms,
            messages_compacted: event.messages_compacted,
            messages_dropped: event.messages_dropped,
            active_messages: event.active_messages,
            summary,
            idle: event.trigger == jcode_compaction_core::IDLE_PRECOMPACTION_TRIGGER,
        };
        let event = StoredReplayEvent {
            timestamp: Utc::now(),
            kind,
        };
        self.memory_profile_cache.replay_events_count += 1;
        self.memory_profile_cache.replay_events_json_bytes += estimate_json_bytes(&event);
        self.replay_events.push(event);
        self.mark_replay_events_append_dirty();
    }

    fn shake_view(&self, start: usize) -> Vec<Message> {
        self.messages[start.min(self.messages.len())..]
            .iter()
            .map(StoredMessage::to_message)
            .collect()
    }

    pub fn preview_shake_stored_messages(
        &self,
        start: usize,
        cfg: &jcode_compaction_core::shake::ShakeConfig,
    ) -> jcode_compaction_core::shake::ShakeOutcome {
        jcode_compaction_core::shake::preview(&self.shake_view(start), cfg)
    }

    /// Apply shake elision to stored messages `[start..]` persistently, so
    /// later requests reuse byte-identical shaken prefixes.
    pub fn shake_stored_messages(
        &mut self,
        start: usize,
        cfg: &jcode_compaction_core::shake::ShakeConfig,
    ) -> jcode_compaction_core::shake::ShakeOutcome {
        let start = start.min(self.messages.len());
        let mut view = self.shake_view(start);
        let outcome = jcode_compaction_core::shake::shake(&mut view, cfg);
        if outcome != jcode_compaction_core::shake::ShakeOutcome::NoChange {
            for (stored, shaken) in self.messages[start..].iter_mut().zip(view) {
                stored.content = shaken.content;
            }
            self.mark_messages_full_dirty();
            self.rebuild_memory_profile_cache();
        }
        outcome
    }

    /// Offload all selected regions before committing any stored message changes.
    pub fn shake_stored_messages_recoverable<E>(
        &mut self,
        start: usize,
        cfg: &jcode_compaction_core::shake::ShakeConfig,
        store: impl FnMut(&str) -> Result<String, E>,
    ) -> Result<jcode_compaction_core::shake::ShakeOutcome, E> {
        let start = start.min(self.messages.len());
        let mut view = self.shake_view(start);
        let outcome = jcode_compaction_core::shake::shake_recoverable(&mut view, cfg, store)?;
        if outcome != jcode_compaction_core::shake::ShakeOutcome::NoChange {
            for (stored, shaken) in self.messages[start..].iter_mut().zip(view) {
                stored.content = shaken.content;
            }
            self.mark_messages_full_dirty();
            self.rebuild_memory_profile_cache();
        }
        Ok(outcome)
    }

    pub fn provider_messages(&mut self) -> &[Message] {
        let needs_full_rebuild = self.provider_messages_cache_mode == PersistVectorMode::Full
            || self.provider_messages_cache_len > self.messages.len();

        if needs_full_rebuild {
            self.provider_messages_cache.clear();
            self.provider_message_prefix_hashes_cache.clear();
            self.provider_messages_cache.reserve(self.messages.len());
            self.provider_message_prefix_hashes_cache
                .reserve(self.messages.len());
            for index in 0..self.messages.len() {
                let message = images::provider_message(&self.id, &self.messages[index]);
                self.push_provider_message_cache_entry(message);
            }
            self.provider_messages_cache_len = self.messages.len();
            self.provider_messages_cache_mode = PersistVectorMode::Clean;
            return &self.provider_messages_cache;
        }

        if self.provider_messages_cache_mode == PersistVectorMode::Append
            && self.provider_messages_cache_len < self.messages.len()
        {
            let appended_len = self.messages.len() - self.provider_messages_cache_len;
            self.provider_messages_cache.reserve(appended_len);
            self.provider_message_prefix_hashes_cache
                .reserve(appended_len);
            for index in self.provider_messages_cache_len..self.messages.len() {
                let message = images::provider_message(&self.id, &self.messages[index]);
                self.push_provider_message_cache_entry(message);
            }
            self.provider_messages_cache_len = self.messages.len();
            self.provider_messages_cache_mode = PersistVectorMode::Clean;
        }

        &self.provider_messages_cache
    }

    pub fn provider_message_prefix_hashes(&mut self) -> &[u64] {
        let _ = self.provider_messages();
        &self.provider_message_prefix_hashes_cache
    }

    pub fn messages_for_provider_uncached(&self) -> Vec<Message> {
        self.messages
            .iter()
            .map(|message| images::provider_message(&self.id, message))
            .collect()
    }

    pub fn messages_for_provider(&mut self) -> Vec<Message> {
        self.provider_messages().to_vec()
    }

    /// Drop heavyweight transcript vectors after remote startup has rendered the
    /// optimistic local history. The authoritative transcript comes from the
    /// server once the connection is established, so keeping another owned copy
    /// in the client only inflates memory during idle remote sessions.
    pub fn strip_transcript_for_remote_client(&mut self) {
        self.messages.clear();
        self.compaction = None;
        self.env_snapshots.clear();
        self.memory_injections.clear();
        self.replay_events.clear();
        self.rebuild_memory_profile_cache();
        self.reset_provider_messages_cache();
        self.reset_persist_state(true);
        self.persist_state.transcript_stripped = true;
    }

    /// Remove all ToolUse content blocks from a specific message.
    /// Used when tool calls are discarded (e.g. due to truncated output / max_tokens).
    pub fn remove_tool_use_blocks(&mut self, message_id: &str) {
        for msg in &mut self.messages {
            if msg.id == *message_id {
                msg.content
                    .retain(|block| !matches!(block, ContentBlock::ToolUse { .. }));
                self.mark_memory_profile_dirty();
                self.mark_messages_full_dirty();
                break;
            }
        }
    }
}

#[path = "session_redaction.rs"]
mod redaction;
#[cfg(test)]
use redaction::redact_json_value;

mod remote_startup_snapshot;
use remote_startup_snapshot::RemoteStartupSessionSnapshot;

#[path = "session/image_archive.rs"]
mod image_archive;
pub mod image_catalog;
#[path = "session/side_questions.rs"]
mod side_questions;
pub use side_questions::load_side_question_history;
mod images;
pub(crate) use images::is_image_annotation;
pub use images::{SessionImage, SessionImageInfo, image_id};

#[cfg(test)]
#[path = "session/image_ids_tests.rs"]
mod image_ids_tests;

#[cfg(test)]
#[path = "session_tests/mod.rs"]
mod tests;

#[cfg(test)]
#[path = "session_tests/shared_compaction.rs"]
mod shared_compaction_tests;

#[cfg(test)]
#[path = "session_tests/context_occupancy.rs"]
mod context_occupancy_tests;

#[cfg(test)]
#[path = "session_tests/shared_payload.rs"]
mod shared_payload_tests;
