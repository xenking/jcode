#![cfg_attr(test, allow(clippy::await_holding_lock))]

/// Store an elided recovery payload in the session's read_result namespace.
pub fn store_recovery_original(session_id: &str, text: &str) -> anyhow::Result<String> {
    crate::tool::result_artifact::save_shake_original(session_id, text)
}

#[path = "agent/session/advisor_review.rs"]
mod advisor_review;
#[path = "agent/recovery/ask_recovery.rs"]
mod ask_recovery;
#[path = "agent/context/await_notices.rs"]
mod await_notices;
#[path = "agent/context/cache_breaker.rs"]
mod cache_breaker;
#[cfg(test)]
#[path = "agent/context/cache_monitor_tests.rs"]
mod cache_monitor_tests;
#[path = "agent/context/compaction.rs"]
mod compaction;
#[path = "agent/session/construction.rs"]
mod construction;
#[path = "agent/context/context_breakdown.rs"]
pub(crate) mod context_breakdown;
#[path = "agent/context/conversation_reset.rs"]
mod conversation_reset;
#[path = "agent/context/environment.rs"]
mod environment;
#[path = "agent/recovery/idle_hibernation.rs"]
mod idle_hibernation;
#[path = "agent/context/inline_output.rs"]
mod inline_output;
#[path = "agent/context/inline_tail.rs"]
mod inline_tail;
#[path = "agent/recovery/interrupts.rs"]
mod interrupts;
#[path = "agent/context/messages.rs"]
mod messages;
#[cfg(test)]
#[path = "agent/session/model_usage_tests.rs"]
mod model_usage_tests;
#[path = "agent/tools/parallel_reads.rs"]
mod parallel_reads;
#[path = "agent/session/pending_model_switch.rs"]
pub(crate) mod pending_model_switch;
#[path = "agent/session/profile.rs"]
mod profile;
#[path = "agent/context/setting_log.rs"]
mod setting_log;
pub(crate) use profile::effective_tool_selection;
pub(crate) use setting_log::SettingCause;
#[path = "agent/context/prompt_context.rs"]
mod prompt_context;
#[path = "agent/context/prompting.rs"]
mod prompting;
#[path = "agent/session/provider.rs"]
pub(crate) mod provider;
#[path = "agent/turn/turn_loops/provider_attempt.rs"]
mod provider_attempt;
#[path = "agent/recovery/reload_resume.rs"]
mod reload_resume;
#[cfg(test)]
#[path = "agent/recovery/reload_resume_tests.rs"]
mod reload_resume_tests;
#[path = "agent/recovery/response_recovery.rs"]
mod response_recovery;
#[path = "agent/session/routing.rs"]
mod routing;
#[path = "agent/recovery/runtime_recovery.rs"]
mod runtime_recovery;
#[path = "agent/session/session_title.rs"]
mod session_title;
#[path = "agent/tools/shake_tools.rs"]
mod shake_tools;
#[path = "agent/session/skill_advice.rs"]
pub(crate) mod skill_advice;
#[path = "agent/turn/spawn_budget.rs"]
mod spawn_budget;
#[path = "agent/session/status.rs"]
mod status;
#[path = "agent/turn/streaming.rs"]
mod streaming;
#[cfg(test)]
#[path = "agent/session/swarm_reminder_tests.rs"]
mod swarm_reminder_tests;
#[path = "agent/tools/tool_handoff.rs"]
mod tool_handoff;
#[cfg(test)]
pub(crate) use tool_handoff::execute_with_background_budget as execute_callback_tool_for_test;
#[path = "agent/tools/status_guidance.rs"]
mod status_guidance;
#[path = "agent/tools/tool_lock.rs"]
mod tool_lock;
#[path = "agent/tools/tool_surface.rs"]
mod tool_surface;
#[path = "agent/tools/tools.rs"]
mod tools;
#[path = "agent/turn/turn_execution.rs"]
mod turn_execution;
#[path = "agent/turn/turn_loop_policy.rs"]
mod turn_loop_policy;
#[path = "agent/turn/turn_loops.rs"]
mod turn_loops;
#[path = "agent/turn/turn_ownership.rs"]
mod turn_ownership;
#[path = "agent/turn/turn_loops/worker_control.rs"]
pub(crate) mod worker_control;
pub(crate) use compaction::PreMoveCompaction;
pub(crate) use reload_resume::{ResumeOutcome, ResumePlan, last_turn_message_for_recovery};
pub(crate) use turn_ownership::{
    RuntimeMutationLease, TurnLease, TurnObserver, TurnPublicationPin,
};
#[path = "agent/turn/turn_streaming_mpsc.rs"]
mod turn_streaming_mpsc;
pub(crate) use streaming::UncheckpointedNativeTool;
pub use streaming::take_relayed_round;
pub use tools::tool_error_result;
#[path = "agent/session/utils.rs"]
mod utils;
use self::streaming::{send_stream_keepalive_mpsc, stream_keepalive_ticker};
use self::tools::{
    cap_sdk_tool_content_for_history, label_session_images, tool_output_side_pane_images,
    tool_output_to_content_blocks,
};
use self::utils::trace_enabled;
use crate::build;
use crate::bus::{Bus, BusEvent, SubagentStatus, ToolEvent, ToolStatus};
use crate::cache_tracker::CacheTracker;
use crate::compaction::{CompactionEvent, CompactionReplayFormat};
use crate::id;
use crate::logging;
use crate::message::{
    ContentBlock, Message, Role, StreamEvent, TOOL_OUTPUT_MISSING_TEXT, ToolCall, ToolDefinition,
};
use crate::protocol::{HistoryMessage, ServerEvent};
use crate::provider::{NativeToolResult, Provider, ProviderRuntimeState};
use crate::session::{GitState, Session, SessionStatus, StoredDisplayRole, StoredMessage};
use crate::skill::SkillRegistry;
use crate::tool::{Registry, ToolContext, ToolExecutionMode};
use anyhow::Result;
use futures::StreamExt;
use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

use interrupts::NoToolCallOutcome;
#[cfg(test)]
use interrupts::PostToolInterruptOutcome;
pub use jcode_agent_runtime::{
    BackgroundToolSignal, GracefulShutdownSignal, InterruptSignal, SoftInterruptMessage,
    SoftInterruptQueue, SoftInterruptSource, StreamError,
};

pub const JCODE_NATIVE_TOOLS: &[&str] = &["selfdev", "desktop_selfdev", "desktop", "communicate"];
static JCODE_REPO_SOURCE_STATE: LazyLock<(Option<String>, Option<bool>)> = LazyLock::new(|| {
    crate::build::get_repo_dir()
        .map(|repo_dir| {
            (
                build::current_git_hash(&repo_dir).ok(),
                build::is_working_tree_dirty(&repo_dir).ok(),
            )
        })
        .unwrap_or((None, None))
});
static WORKING_GIT_STATE_CACHE: LazyLock<StdMutex<HashMap<PathBuf, Option<GitState>>>> =
    LazyLock::new(|| StdMutex::new(HashMap::new()));
const STREAM_KEEPALIVE_PONG_ID: u64 = 0;
/// Share of the context a cold-cache shake must free to be applied when no
/// fold follows it. A smaller cut loses tool output for no real saving.
const COLD_SHAKE_MIN_SAVINGS_PERCENT: usize = 10;

#[derive(Clone, Copy)]
enum CompactionBoundary {
    Request,
    Idle,
}

#[path = "agent/context/cache_request.rs"]
mod cache_request;
#[path = "agent/tools/tool_replay.rs"]
mod tool_replay;
use cache_request::kv_cache_request_event;

impl Agent {
    /// Cache-retention provider. Refine generic OpenAI only with a pinned credential mode.
    fn kv_cache_provider_identity(&self) -> String {
        let name = self.provider.name().to_string();
        if !name.eq_ignore_ascii_case("openai") {
            return name;
        }
        match self.provider.active_explicit_credential() {
            Some(jcode_provider_core::ResolvedCredential::ApiKey) => "openai-api".into(),
            Some(jcode_provider_core::ResolvedCredential::Oauth) => "openai-oauth".into(),
            None => name,
        }
    }

    /// Prompt caches are per OAuth account; attribute failover to the account, not an eviction.
    fn kv_cache_account_identity(&self) -> Option<String> {
        if self.provider.active_resolved_credential()
            != Some(jcode_provider_core::ResolvedCredential::Oauth)
        {
            return None;
        }
        // An unbound runtime authenticates with the globally active account.
        self.provider.oauth_account_label().or_else(|| {
            match jcode_provider_core::parse_provider_hint(self.provider.name()) {
                Some(jcode_provider_core::ActiveProvider::Claude) => {
                    crate::auth::claude::active_account_label()
                }
                Some(jcode_provider_core::ActiveProvider::OpenAI) => {
                    crate::auth::codex::active_account_label()
                }
                _ => None,
            }
        })
    }

    #[cfg(test)]
    fn begin_kv_cache_monitor_request(&mut self, event: &ServerEvent, model: &str) {
        self.begin_kv_cache_monitor_request_for(event, model, &[]);
    }

    /// Begin cache telemetry for a request whose exact provider messages are
    /// known. A provider that appends an effort update reports it here; the
    /// classifier never infers one from the stored transcript.
    fn begin_kv_cache_monitor_request_for(
        &mut self,
        event: &ServerEvent,
        model: &str,
        messages: &[Message],
    ) {
        let ServerEvent::KvCacheRequest {
            system_static_hash,
            tools_hash,
            messages_hash,
            message_hashes,
            message_count,
            tool_count,
            ..
        } = event
        else {
            return;
        };
        let effort_plan = self.provider.responses_effort_wire_plan(messages);
        let provider = self.kv_cache_provider_identity();
        let route = crate::kv_cache_monitor::RequestRoute {
            // Codex OAuth publishes no retention. The cold-cache estimate lets
            // a long idle gap explain its miss instead of reading as unknown.
            cache_ttl_secs: crate::provider::cache_ttl_for_provider_model(&provider, Some(model))
                .or_else(|| {
                    crate::provider::shake_cache_ttl_for_provider_model(&provider, Some(model))
                }),
            ttl_is_estimate: crate::provider::cache_ttl_is_estimate(&provider),
            provider,
            model: model.to_string(),
            upstream_provider: self.last_upstream_provider.clone(),
            account: self.kv_cache_account_identity(),
            reasoning_effort: effort_plan.top_level,
            appended_effort_update: effort_plan.appended_update.map(|update| {
                jcode_base::kv_cache_monitor::EffortUpdate {
                    from: update.from.unwrap_or_else(|| "default".to_owned()),
                    to: update.to,
                }
            }),
        };
        let signature = crate::kv_cache_monitor::RequestSignature {
            system_static_hash: *system_static_hash,
            tools_hash: *tools_hash,
            tool_count: *tool_count,
            messages_hash: *messages_hash,
            message_hashes: message_hashes.clone(),
            message_count: *message_count,
        };
        self.kv_cache_monitor.begin_request(route, signature);
    }

    /// Classify the completed request's usage. Returns the event to send when
    /// the request missed the KV cache.
    #[cfg(test)]
    fn finish_kv_cache_monitor_request(
        &mut self,
        input: u64,
        cache_read: Option<u64>,
        cache_creation: Option<u64>,
    ) -> Option<ServerEvent> {
        self.finish_kv_cache_monitor_request_with_reconnect(
            input,
            cache_read,
            cache_creation,
            false,
        )
    }

    fn finish_kv_cache_monitor_request_with_reconnect(
        &mut self,
        input: u64,
        cache_read: Option<u64>,
        cache_creation: Option<u64>,
        reconnected: bool,
    ) -> Option<ServerEvent> {
        let reusable = crate::compaction::reusable_cache_tokens_from_usage(
            self.provider.name(),
            input,
            cache_read,
            cache_creation,
        );
        // The whole prefix this request carried. A request can never read back
        // more cache than the content it sent, so a materially smaller request
        // is a content drop, not evidence that the provider evicted a prefix it
        // never received.
        let prefix = crate::compaction::effective_context_tokens_from_usage(
            self.provider.name(),
            input,
            cache_read,
            cache_creation,
        );
        let miss =
            self.kv_cache_monitor
                .finish_request_with_prefix(reusable, Some(prefix), cache_read);
        if !self.session.is_ephemeral()
            && reusable > 0
            && let Err(error) = self.kv_cache_monitor.save_checkpoint(self.session.id())
        {
            logging::warn(&format!(
                "Failed to save KV cache baseline for {}: {error}",
                self.session.id()
            ));
        }
        let miss = miss?;
        let reconnected = reconnected
            && miss.documented_cause.is_none()
            && matches!(
                miss.reason,
                crate::kv_cache_monitor::MissReason::LowRead
                    | crate::kv_cache_monitor::MissReason::ZeroRead
            );
        let expected_refresh = miss.reason.is_expected_rewrite();
        let label = if expected_refresh {
            "KV_CACHE_REFRESH"
        } else {
            "KV_CACHE_MISS"
        };
        let diagnostic = format!(
            "{label} session={} reason={} harness_caused={} missed={} expected={} read={} documented={:?}{} detail={:?}",
            self.session.id(),
            miss.reason.id(),
            miss.reason.harness_caused(),
            miss.missed_tokens,
            miss.expected_tokens,
            miss.read_tokens,
            miss.documented_cause,
            if reconnected {
                " reconnect_before_request=true"
            } else {
                ""
            },
            miss.detail,
        );
        if expected_refresh {
            logging::info(&diagnostic);
        } else {
            logging::warn(&diagnostic);
        }
        Some(ServerEvent::KvCacheMiss {
            reason: if reconnected {
                "after_websocket_reconnect".into()
            } else {
                miss.reason.id().to_string()
            },
            harness_caused: miss.reason.harness_caused(),
            missed_tokens: miss.missed_tokens,
            expected_tokens: miss.expected_tokens,
            read_tokens: miss.read_tokens,
            message: if reconnected {
                format!("{} [after WebSocket reconnect]", miss.message())
            } else {
                miss.message()
            },
            documented_cause: miss.documented_cause,
        })
    }
}

/// Usage refresh clients need after a compaction shrinks the transcript.
///
/// Clients derive the context-usage percentage from the last usage report, and
/// a compaction makes that report describe content that no longer exists. Send
/// the post-compaction size as an ordinary usage report so the composer pill,
/// the sidebar and the mobile header follow the compaction instead of staying
/// at the pre-compaction figure. The summarizing provider call carries no
/// meaningful cache state, so the cache counters are zero rather than inherited.
pub(crate) fn compaction_context_usage_event(
    post_tokens: Option<u64>,
    effective_budget: Option<usize>,
) -> Option<ServerEvent> {
    let post_tokens = post_tokens?;
    Some(ServerEvent::TokenUsage {
        output_tps_milli: None,
        input: post_tokens,
        output: 0,
        cache_read_input: Some(0),
        cache_creation_input: Some(0),
        effective_budget,
    })
}
/// Token usage from the last API request
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_input_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
}

#[derive(Debug, Clone)]
struct RewindUndoSnapshot {
    messages: Vec<StoredMessage>,
    compaction: Option<Arc<crate::session::StoredCompactionState>>,
    removed_compaction_events: Vec<(usize, crate::session::StoredReplayEvent)>,
    provider_session_id: Option<String>,
    session_provider_session_id: Option<String>,
    visible_message_count: usize,
}

struct TurnFailover {
    selected_provider: Arc<dyn Provider>,
    provider_key: Option<String>,
    route_api_method: Option<String>,
    provider_session: TurnProviderSession,
}

enum TurnProviderSession {
    Reset,
    Restore(Option<String>),
}

struct PinnedProvider {
    pin: jcode_session_types::routing::RoutingRoutePin,
    provider: Arc<dyn Provider>,
}

pub struct Agent {
    turn_ownership: turn_ownership::TurnOwnership,
    provider: Arc<dyn Provider>,
    turn_failover: Option<TurnFailover>,
    /// Model of the provider that served the turn, kept across failover
    /// teardown so an aborted turn still attributes its usage.
    turn_serving_model: Option<String>,
    pinned_provider: Option<PinnedProvider>,
    registry: Registry,
    skills: Arc<SkillRegistry>,
    session: Session,
    active_skill: Option<String>,
    allowed_tools: Option<HashSet<String>>,
    disabled_tools: HashSet<String>,
    /// Tool selection before the session's agent profile narrows it. The
    /// effective `allowed_tools`/`disabled_tools` are recomputed from this
    /// whenever the session (and so its profile) changes.
    base_tool_selection: (Option<HashSet<String>>, HashSet<String>),
    /// Generation-scoped ownership of this Agent's global tool-policy entry.
    _tool_policy_registration: crate::tool::SessionToolPolicyRegistration,
    /// The tool list the provider has seen, frozen for prompt-cache stability.
    tool_lock: tool_lock::ToolLock,
    /// Provider-specific session ID for conversation resume (e.g., Claude Code CLI session)
    provider_session_id: Option<String>,
    /// The routing service has another account for this session, so a spent
    /// allowance or rejected credential must reach it on the first occurrence,
    /// not after the provider's own same-account retries. A throttle that
    /// clears shortly is still retried in place, which keeps the prompt cache.
    routing_fail_fast_limits: bool,
    /// Last upstream provider (OpenRouter) observed for this session
    last_upstream_provider: Option<String>,
    /// Last observed transport/connection type for this session
    last_connection_type: Option<String>,
    /// Last provider-supplied human-readable transport detail for this session
    last_status_detail: Option<String>,
    /// Pending swarm alerts to inject into the next turn
    pending_alerts: Vec<String>,
    /// Tool call ids observed in the current session transcript.
    tool_call_ids: HashSet<String>,
    /// Tool result ids observed in the current session transcript.
    tool_result_ids: HashSet<String>,
    /// Number of stored session messages already indexed for missing tool-output repair.
    tool_output_scan_index: usize,
    /// Soft interrupt queue: messages to inject at next safe point without cancelling
    /// Uses std::sync::Mutex so it can be accessed without async, even while agent is processing
    soft_interrupt_queue: SoftInterruptQueue,
    /// Signal from client to move the currently executing tool to background
    background_tool_signal: InterruptSignal,
    /// Signal to gracefully stop generation (checkpoint partial response and exit)
    graceful_shutdown: InterruptSignal,
    /// Whether this process generated the stored session title. Lets the third
    /// turn refine its own title without ever replacing a caller-chosen one.
    auto_title_owned: bool,
    /// Client-side cache tracking for detecting append-only violations
    cache_tracker: CacheTracker,
    /// Classifies provider-reported KV cache misses for every client.
    kv_cache_monitor: crate::kv_cache_monitor::KvCacheMonitor,
    last_prefix_session: Option<String>,
    cache_breaker: cache_breaker::CacheBreaker,
    /// Last token usage from API request (for debug socket queries)
    last_usage: TokenUsage,
    sent_tool_surface: Option<tool_replay::ToolSurface>,
    compaction_persist_pending: bool,
    /// Before/after token counts from the last context-limit auto-recovery,
    /// consumed when the turn loop announces the compaction to clients.
    last_recovery_compaction: Option<(u64, u64, usize)>,
    /// Frozen system-prompt inputs and the skills announced since.
    prompt: prompt_context::PromptContext,
    /// Whether memory features are enabled for this session
    memory_enabled: bool,
    /// One-step undo snapshot captured before the most recent rewind.
    rewind_undo_snapshot: Option<RewindUndoSnapshot>,
    /// Channel for tools to request stdin input from the user
    stdin_request_tx: Option<tokio::sync::mpsc::UnboundedSender<crate::tool::StdinInputRequest>>,
    /// Canonical reducer-backed view of runtime provider/model selection.
    provider_runtime_state: ProviderRuntimeState,
    /// Presentation layer: the worker output tail published to a swarm coordinator.
    inline_output: inline_tail::InlineOutput,
    /// A daemon wake may drive a runtime restored after idle unload without a client.
    pub(crate) restored_from_idle_unload: bool,
    /// Prevent duplicate content uploads when shutdown/finalization is invoked
    /// more than once for the same in-memory agent.
    transcript_telemetry_sent: bool,
    /// A provisional Agent defers the process-level telemetry session until it
    /// commits. Reload reconnects replace it with the resumed session first, so
    /// it never begins or ends one (that was a phantom zero-turn session plus
    /// sync file I/O on every reconnect's accept path).
    telemetry_session_deferred: bool,
    session_hook_state: SessionHookState,
    attached_for_view: bool,
    /// Whether reasoning effort was explicitly chosen by the user or restored from a saved session.
    reasoning_effort_user_override: bool,
    /// What the chat log last said about provider, model, effort and mode.
    setting_log: setting_log::SettingLog,
    /// Why the next setting change happens, when the caller knows.
    setting_cause: Option<SettingCause>,
    /// Whether the Jarvis default reasoning effort (`none`) has already been applied to this session.
    jarvis_default_effort_applied: bool,
    /// Per-turn gateway policy. Never stored in the conversation or given to children.
    pub(crate) hosted_jarvis: Option<jcode_serverless::gateway::JarvisMode>,
    /// One logical runtime session, independent of the process-global legacy
    /// telemetry slot and of any TUI clients viewing this agent.
    concurrency_session: Option<crate::telemetry::ConcurrencySession>,
}

enum SessionHookState {
    Inactive,
    PendingCreate,
    Started,
}

impl Agent {
    pub(crate) fn server_turn_observer(&self) -> TurnObserver {
        self.turn_ownership.observer()
    }

    pub(crate) fn claim_runtime_mutation(&self) -> Result<RuntimeMutationLease> {
        self.turn_ownership.claim_mutation()
    }

    pub(crate) fn claim_server_turn(&self) -> Result<TurnLease> {
        self.turn_ownership.claim(self.session.id())
    }

    pub(crate) fn validate_server_turn(&self, lease: &TurnLease) -> Result<()> {
        self.turn_ownership.validate(lease)
    }

    fn refresh_agents_md_snapshot(&mut self) {
        let working_dir = self.session.working_dir().map(std::path::Path::new);
        self.prompt.reset_sources(
            crate::prompt::load_agents_md_files_from_dir(working_dir),
            working_dir,
        );
        self.refresh_prompt_skills_snapshot();
    }

    /// Re-capture the frozen skills list. Only called at session boundaries
    /// (new/restored session, working directory change), never mid-turn.
    fn refresh_prompt_skills_snapshot(&mut self) {
        let skills = self.current_prompt_skill_infos();
        self.prompt.set_skills(skills);
    }

    fn current_prompt_skill_infos(&self) -> Vec<crate::prompt::SkillInfo> {
        Self::prompt_skill_infos(&self.current_skills_snapshot())
    }

    fn prompt_skill_infos(skills: &SkillRegistry) -> Vec<crate::prompt::SkillInfo> {
        skills
            .list_for_model()
            .into_iter()
            .map(|skill| crate::prompt::SkillInfo {
                name: skill.name.clone(),
                description: skill.description.clone(),
            })
            .collect()
    }

    fn should_track_client_cache(&self) -> bool {
        jcode_env::var("JCODE_TRACK_CLIENT_CACHE").is_ok_and(|value| {
            let value = value.trim();
            !value.is_empty() && value != "0" && !value.eq_ignore_ascii_case("false")
        })
    }

    fn build_base(
        provider: Arc<dyn Provider>,
        registry: Registry,
        session: Session,
        allowed_tools: Option<HashSet<String>>,
        disabled_tools: HashSet<String>,
    ) -> Self {
        let t = Instant::now();
        provider.set_session_id(session.id());
        let skills = SkillRegistry::shared_snapshot();
        let skills_ms = t.elapsed().as_millis();
        let tool_config = &crate::config::config().tools;
        let working_dir = session.working_dir().map(std::path::Path::new);
        let t = Instant::now();
        let agents_md_snapshot = crate::prompt::load_agents_md_files_from_dir(working_dir);
        let static_prompt = prompt_context::StaticPromptState::bootstrap(working_dir);
        let agents_md_ms = t.elapsed().as_millis();
        let prompt = prompt_context::PromptContext::new(agents_md_snapshot, static_prompt);
        let initial_provider_model = provider.model();
        let base_tool_selection = (allowed_tools, disabled_tools);
        let ((allowed_tools, disabled_tools), tool_policy_registration) =
            profile::register_session_selection(&base_tool_selection, &session);
        crate::tool::install_creation_ceiling(session.id(), session.tool_allowlist.as_deref());
        let mut agent = Self {
            turn_ownership: Default::default(),
            provider,
            turn_failover: None,
            turn_serving_model: None,
            pinned_provider: None,
            registry,
            skills,
            session,
            active_skill: None,
            allowed_tools,
            disabled_tools,
            base_tool_selection,
            _tool_policy_registration: tool_policy_registration,
            tool_lock: tool_lock::ToolLock::new(tool_config.mcp_tools),
            provider_session_id: None,
            routing_fail_fast_limits: false,
            last_upstream_provider: None,
            last_connection_type: None,
            last_status_detail: None,
            pending_alerts: Vec::new(),
            tool_call_ids: HashSet::new(),
            tool_result_ids: HashSet::new(),
            tool_output_scan_index: 0,
            soft_interrupt_queue: Arc::new(std::sync::Mutex::new(Vec::new())),
            background_tool_signal: InterruptSignal::new(),
            graceful_shutdown: InterruptSignal::new(),
            auto_title_owned: false,
            cache_tracker: CacheTracker::new(),
            kv_cache_monitor: Default::default(),
            last_prefix_session: None,
            cache_breaker: Default::default(),
            last_usage: TokenUsage::default(),
            sent_tool_surface: None,
            compaction_persist_pending: false,
            last_recovery_compaction: None,
            prompt,
            memory_enabled: crate::config::config().features.memory,
            rewind_undo_snapshot: None,
            stdin_request_tx: None,
            provider_runtime_state: ProviderRuntimeState::observed(initial_provider_model),
            inline_output: inline_tail::InlineOutput::default(),
            restored_from_idle_unload: false,
            transcript_telemetry_sent: false,
            telemetry_session_deferred: false,
            session_hook_state: SessionHookState::Inactive,
            attached_for_view: false,
            reasoning_effort_user_override: false,
            setting_log: setting_log::SettingLog::default(),
            setting_cause: None,
            jarvis_default_effort_applied: false,
            hosted_jarvis: None,
            concurrency_session: None,
        };
        let t = Instant::now();
        agent.refresh_prompt_skills_snapshot();
        // An existing session keeps the inputs its prompt was built from.
        agent.adopt_recorded_prompt_inputs();
        agent.restore_pinned_skill();
        agent.refresh_tool_call_snapshot();
        logging::info(&format!(
            "[TIMING] agent build_base: skills={skills_ms}ms, agents_md={agents_md_ms}ms, prompt_skills={}ms",
            t.elapsed().as_millis()
        ));
        agent
    }

    fn current_skills_snapshot(&self) -> Arc<SkillRegistry> {
        // Global skills come from the process-wide shared registry; the
        // project-local overlay is composed fresh from this session's
        // workspace root so per-repo skills are session-scoped, immediately
        // visible, and never leak across sessions (issue #457).
        let global = self
            .registry
            .skills()
            .try_read()
            .map(|skills| Arc::new(skills.clone()))
            .unwrap_or_else(|_| self.skills.clone());
        let working_dir = self.session.working_dir().map(std::path::Path::new);
        Arc::new(SkillRegistry::effective_for_working_dir(
            &global,
            working_dir,
        ))
    }

    pub fn available_skill_names(&self) -> Vec<String> {
        self.current_skills_snapshot()
            .list()
            .iter()
            .map(|skill| skill.name.clone())
            .collect()
    }

    fn seed_compaction_from_session(&mut self) {
        logging::info(&format!(
            "seed_compaction_from_session: session has {} messages",
            self.session.message_count()
        ));
        let compaction = self.registry.compaction();
        let mut manager = match compaction.try_write() {
            Ok(manager) => manager,
            Err(_) => {
                logging::warn(
                    "seed_compaction_from_session: compaction lock unavailable, skipping restore",
                );
                return;
            }
        };
        self.reset_compaction_manager_from_session(&mut manager);
        let sanitized_state = if manager.discard_oversized_openai_native_compaction() {
            Some(manager.persisted_state())
        } else {
            None
        };
        logging::info(&format!(
            "seed_compaction_from_session: seeded compaction with {} messages",
            self.session.message_count()
        ));
        drop(manager);
        if let Some(state) = sanitized_state {
            self.session.adopt_compaction(state);
            self.persist_session_best_effort("sanitized oversized OpenAI native compaction");
        }
    }

    fn sync_memory_dedup_state_from_session(&self) {
        crate::memory::sync_injected_memories(
            self.session.id(),
            &self.session.injected_memory_ids(),
        );
    }

    /// Model-facing User role, but never a human input in the transcript.
    fn append_model_reminder(&mut self, text: &str) -> Message {
        let mut message = Message::user(text);
        self.add_message_with_display_role(
            Role::User,
            message.content.clone(),
            Some(StoredDisplayRole::System),
        );
        message.timestamp = self.session.last_message().and_then(|m| m.timestamp);
        message
    }

    pub(super) fn prepare_memory_injection_message(
        &mut self,
        history: &[Message],
        memory: &crate::memory::PendingMemory,
    ) -> Option<(Message, bool)> {
        let text = format!("<system-reminder>\n{}\n</system-reminder>", memory.prompt);
        // Pending-memory dedup expires. The active provider history is the
        // authority on whether these exact bytes are still present, even
        // after process restart. Compaction may remove them from that view.
        if history.iter().rev().any(|message| {
            matches!(message.content.as_ref(), [ContentBlock::Text { text: previous, .. }] if previous == &text)
        }) {
            return None;
        }
        let persist = crate::config::config().features.persist_memory_injections;
        // Capture the index for the human-facing recall card before appending
        // the provider block. Save both in the same journal update.
        self.record_memory_injection_in_session(memory);
        let message = if persist {
            self.append_model_reminder(&text)
        } else {
            Message::user(&text)
        };
        self.persist_session_best_effort("memory injection");
        Some((message, persist))
    }

    fn persist_session_best_effort(&mut self, context: &str) {
        if let Err(err) = self.session.save() {
            logging::warn(&format!(
                "Failed to persist {} for session {}: {}",
                context,
                self.session.id(),
                err
            ));
        }
    }

    fn reset_runtime_state_for_session_change(&mut self) {
        self.attached_for_view = false;
        self.refresh_tool_call_snapshot();
        self.restore_pinned_skill();
        self.last_upstream_provider = None;
        self.last_connection_type = None;
        self.last_status_detail = None;
        self.pending_alerts.clear();
        self.reset_tool_output_tracking();
        if let Ok(mut queue) = self.soft_interrupt_queue.lock() {
            queue.clear();
        }
        self.background_tool_signal.reset();
        self.graceful_shutdown.reset();
        self.cache_tracker.reset();
        self.kv_cache_monitor.reset();
        self.last_usage = TokenUsage::default();
        // A new or restored session starts cold; a restore re-reads the
        // sent tool list afterwards.
        self.tool_lock.unlock_cold();
        self.sent_tool_surface = None;
        self.compaction_persist_pending = false;
        self.tool_lock.rearm_late_register();
        self.rewind_undo_snapshot = None;
    }

    fn sync_session_compaction_state_from_manager(
        &mut self,
        manager: &crate::compaction::CompactionManager,
    ) {
        if let Err(err) = self.persist_compaction_checkpoint(manager) {
            logging::error(&format!(
                "Failed to persist compaction state for session {}: {}",
                self.session.id(),
                err
            ));
        }
    }

    fn persist_compaction_checkpoint(
        &mut self,
        manager: &crate::compaction::CompactionManager,
    ) -> Result<()> {
        if !manager.persisted_state_matches(self.session.compaction().as_deref()) {
            self.session.adopt_compaction(manager.persisted_state());
            self.compaction_persist_pending = true;
        }
        if self.compaction_persist_pending {
            self.session
                .save()
                .map_err(|err| err.context("persisting provider compaction checkpoint"))?;
            self.compaction_persist_pending = false;
        }
        Ok(())
    }

    /// Append the transcript divider for a compaction that was just applied.
    ///
    /// The row lives in the persisted replay log, so it survives reloads and is
    /// delivered to every client instead of only the connection that happened to
    /// witness the completion. `method` names what replaced the folded history:
    /// the artifact kind is what a reader needs to know, not the trigger label.
    fn record_compaction_divider(&mut self, event: &crate::compaction::CompactionEvent) {
        if event.trigger == crate::compaction::CACHE_EXPIRY_COMPACTION_TRIGGER {
            let expired_request = self.persisted_last_provider_request_at().map(Into::into);
            self.session.apply_cache_clock(crate::session::CacheClock {
                last_expiry_compaction_for: expired_request,
                ..self.session.cache_clock()
            });
        }
        let summary = self
            .session
            .compaction()
            .map(|state| state.summary_text.clone());
        self.session
            .record_compaction_event(event, event.method.as_deref(), summary.as_deref());
    }

    /// Build the client-facing divider for a provider-native compaction.
    ///
    /// The same event is written to the replay log and sent to attached
    /// clients, so a reloaded transcript keeps the post-compaction size instead
    /// of the prompt usage the compaction replaced.
    fn native_compaction_event(
        trigger: String,
        pre_tokens: Option<u64>,
        post_tokens: Option<u64>,
        compacted_count: usize,
    ) -> crate::compaction::CompactionEvent {
        crate::compaction::CompactionEvent {
            trigger,
            method: Some("native".to_string()),
            pre_tokens,
            post_tokens,
            tokens_saved: pre_tokens
                .zip(post_tokens)
                .map(|(pre, post)| pre.saturating_sub(post)),
            duration_ms: None,
            messages_dropped: None,
            messages_compacted: Some(compacted_count),
            summary_chars: None,
            active_messages: None,
        }
    }

    fn apply_openai_native_compaction(
        &mut self,
        encrypted_content: String,
        compacted_count: usize,
    ) -> Result<(Option<u64>, Option<u64>)> {
        // Measure the context before and after so clients can show what the
        // compaction did. OpenAI does not report these sizes for native
        // compaction, so jcode's own estimate is the best available figure.
        let compaction = self.registry.compaction();
        let pre_tokens = compaction
            .try_read()
            .ok()
            .map(|manager| manager.token_estimate_with(self.session.provider_messages()) as u64);
        let encrypted_content_len = encrypted_content.len();
        let history = self.session.provider_messages();
        let readable = crate::compaction::native_compaction_transcript_summary(
            &history[..compacted_count.min(history.len())],
        );
        let (summary_text, openai_encrypted_content) =
            if crate::provider::openai_request::openai_encrypted_content_is_sendable(
                &encrypted_content,
            ) {
                (readable.unwrap_or_default(), Some(encrypted_content))
            } else {
                logging::warn(&format!(
                    "Discarding oversized OpenAI native compaction payload before persist ({} chars)",
                    encrypted_content_len,
                ));
                (
                    crate::compaction::oversized_native_summary(encrypted_content_len, readable),
                    None,
                )
            };
        let state = crate::session::StoredCompactionState {
            summary_text,
            plan_context: None,
            openai_encrypted_content: openai_encrypted_content.map(Into::into),
            snapcompact: None,
            covers_up_to_turn: compacted_count,
            original_turn_count: compacted_count,
            compacted_count,
        };

        self.session.adopt_compaction(Some(state.clone()));
        let mut post_tokens = None;
        if let Ok(mut manager) = compaction.try_write() {
            manager.set_active_model(Some(self.provider.name()), Some(&self.provider.model()));
            manager.set_budget(self.provider.context_window());
            manager.restore_persisted_stored_state_with(&state, &self.session);
            post_tokens =
                Some(manager.token_estimate_with(self.session.provider_messages()) as u64);
        }

        self.cache_tracker.reset();
        self.kv_cache_monitor.reset();
        self.tool_lock.unlock_cold();
        self.tool_lock.rearm_late_register();
        self.provider_session_id = None;
        self.session.forget_provider_session();
        if self.session.pinned_skill().is_some() {
            self.active_skill = self.session.pinned_skill().map(str::to_owned);
            self.announce_active_skill();
        }
        self.session.save()?;
        crate::runtime_memory_log::emit_event(
            crate::runtime_memory_log::RuntimeMemoryLogEvent::new(
                "native_compaction_applied",
                "provider_native_compaction_persisted",
            )
            .with_session_id(self.session.id().to_owned())
            .force_attribution(),
        );
        Ok((pre_tokens, post_tokens))
    }

    /// Prompt-cache TTL for cache-expiry triggers: `[compaction] cache_ttl_secs`
    /// when set, else the conservative provider estimate (None = never expires).
    fn cache_expiry_ttl_secs(&self, manager: &crate::compaction::CompactionManager) -> Option<u64> {
        let configured = manager.effective_config().cache_ttl_secs;
        if configured > 0 {
            return Some(configured);
        }
        let model = self.provider.model();
        crate::provider::shake_cache_ttl_for_provider_model(self.provider.name(), Some(&model))
    }

    fn cache_expiry_already_compacted(
        &self,
        manager: &crate::compaction::CompactionManager,
        now: std::time::SystemTime,
        ttl: Option<u64>,
    ) -> bool {
        self.session
            .last_cache_expiry_compaction_for()
            .is_some_and(|compacted_for| {
                manager.expired_cache_response(now, ttl) == Some(compacted_for.into())
            })
    }

    /// Only an expired provider cache permits an in-place shake. Ordinary
    /// compaction applies shake to its private summarizer input instead.
    /// `fold_instead` skips the cold-cache shake because the cold fold will
    /// reduce this request alone (see `cold_shake_reaches_request_target`).
    ///
    /// `fold_planned` says a cold-cache fold will reduce this request anyway.
    /// Without one, a cold shake has to earn its place: on 2026-11-20 it cut
    /// three tool outputs out of a 102K context to save 4K (4%). Below
    /// [`COLD_SHAKE_MIN_SAVINGS_PERCENT`] the history is left alone and the
    /// transcript says the cache went cold instead.
    fn maybe_shake_at(
        &mut self,
        manager: &mut crate::compaction::CompactionManager,
        now: std::time::SystemTime,
        boundary: CompactionBoundary,
        fold_instead: bool,
        fold_planned: bool,
    ) -> Option<(String, Option<CompactionEvent>)> {
        let ttl = self.cache_expiry_ttl_secs(manager);
        // Method order is remote, snapcompact, handoff, shake, soft: when
        // snapcompact can archive this compaction the bitmap archive wins, and
        // no pre-compaction shake runs.
        let snapcompact_preferred =
            manager.effective_config().snapcompact && self.provider.supports_image_input();
        let plan = manager.plan_shake_with(
            self.session.provider_messages(),
            now,
            ttl,
            snapcompact_preferred,
        );
        let (reason, mut cfg) = plan?;
        if reason != crate::compaction::ShakeReason::CacheExpiry
            || (fold_instead
                || manager.attempted_cache_expiry_compaction()
                || self.cache_expiry_already_compacted(manager, now, ttl))
        {
            return None;
        }
        let started = Instant::now();
        let start = manager.active_start(self.session.provider_messages());
        let tokens_before = manager.effective_token_count_with(self.session.provider_messages());
        if !fold_planned {
            cfg.min_savings_tokens = cfg
                .min_savings_tokens
                .max(tokens_before * COLD_SHAKE_MIN_SAVINGS_PERCENT / 100);
        }
        let session_id = self.session.id().to_owned();
        let outcome = match self
            .session
            .shake_stored_messages_recoverable(start, &cfg, |text| {
                crate::tool::result_artifact::save_shake_original(&session_id, text)
            }) {
            Ok(outcome) => outcome,
            Err(error) => {
                logging::warn(&format!(
                    "[compaction] cannot store shake originals: {error:#}"
                ));
                return None;
            }
        };
        manager.record_shake(reason, outcome);
        let tokens_after = manager.effective_token_count_with(self.session.provider_messages());
        logging::info(&format!(
            "[compaction] strategy={} tokens_before={} tokens_after={} changed={}",
            reason.label(),
            tokens_before,
            tokens_after,
            outcome != crate::compaction::ShakeOutcome::NoChange,
        ));
        // A shake rewrites the provider-facing prefix exactly like a
        // compaction, so it reports through the same event and divider. Clients
        // used to learn nothing: only the log line hinted that the cold request
        // had been reduced.
        let event = match outcome {
            crate::compaction::ShakeOutcome::Shaken {
                regions_elided,
                tokens_saved,
            } => Some(CompactionEvent {
                trigger: reason.label().to_string(),
                method: Some("shake".to_string()),
                pre_tokens: Some(tokens_before as u64),
                post_tokens: Some(tokens_after as u64),
                tokens_saved: Some(tokens_saved as u64),
                duration_ms: Some(started.elapsed().as_millis() as u64),
                messages_dropped: None,
                messages_compacted: Some(regions_elided),
                summary_chars: None,
                active_messages: None,
            }),
            crate::compaction::ShakeOutcome::NoChange => None,
        };
        if let Some(event) = event.as_ref() {
            // Record the divider here instead of through the caller's single
            // compaction-event slot: a hard compact triggered right after the
            // shake would overwrite that slot and leave the shake invisible.
            self.note_compaction_applied();
            self.record_compaction_divider(event);
            self.session.apply_cache_clock(crate::session::CacheClock {
                last_expiry_compaction_for: manager
                    .expired_cache_response(now, ttl)
                    .map(Into::into),
                ..self.session.cache_clock()
            });
            self.persist_session_best_effort("shake compaction");
        }
        if event.is_some() {
            let detail = format!(
                "🧊 Cache cold · {} · ~{}K → ~{}K tok",
                reason.label(),
                tokens_before / 1000,
                tokens_after / 1000,
            );
            return Some((detail, event));
        }
        // Nothing was trimmed. When a fold follows, its divider tells the
        // story; otherwise report the estimated cold request size once.
        if fold_planned || matches!(boundary, CompactionBoundary::Idle) {
            return None;
        }
        // The message estimate leaves out the system prompt and tool schemas,
        // and the provider's own count lives in memory, so right after a daemon
        // restart this said "76K" for a 116K prompt (2026-11-25). The cache
        // checkpoint keeps the last request's real size across the restart.
        let prompt_tokens = tokens_before.max(
            self.kv_cache_monitor
                .last_request_tokens()
                .and_then(|tokens| usize::try_from(tokens).ok())
                .unwrap_or(0),
        );
        let detail = format!("🧊 Cache cold · ~{}K tok prompt", prompt_tokens / 1000);
        let already_noted = self.session.replay_events().last().is_some_and(|last| {
            matches!(
                &last.kind,
                crate::session::StoredReplayEventKind::Compaction { method: Some(method), .. }
                    if method == crate::session::CACHE_COLD_DIVIDER_METHOD
            ) && (chrono::Utc::now() - last.timestamp).num_seconds() < 120
        });
        if already_noted {
            // A retried request is the same cold cache, not a second one.
            return Some((detail, None));
        }
        let event = CompactionEvent {
            trigger: reason.label().to_string(),
            method: Some(crate::session::CACHE_COLD_DIVIDER_METHOD.to_string()),
            pre_tokens: Some(prompt_tokens as u64),
            post_tokens: Some(prompt_tokens as u64),
            tokens_saved: Some(0),
            duration_ms: None,
            messages_dropped: None,
            messages_compacted: None,
            summary_chars: None,
            active_messages: None,
        };
        self.session
            .record_compaction_event(&event, event.method.as_deref(), None);
        self.persist_session_best_effort("cold cache notice");
        Some((detail, Some(event)))
    }

    fn prefer_cold_cache_fold(
        &mut self,
        manager: &crate::compaction::CompactionManager,
        target: Option<usize>,
        fold_planned: bool,
    ) -> bool {
        // One cold cache, one reduction. Do not trim a prefix that the fold
        // would rewrite anyway.
        fold_planned
            && target.is_some_and(|target| {
                !manager.cold_shake_reaches_request_target(self.session.provider_messages(), target)
            })
    }

    fn maybe_cache_expiry_compaction(
        &mut self,
        manager: &mut crate::compaction::CompactionManager,
        now: std::time::SystemTime,
        boundary: CompactionBoundary,
    ) -> bool {
        let ttl = self.cache_expiry_ttl_secs(manager);
        let messages = self.session.provider_messages();
        if !manager.plan_cache_expiry_compaction(messages, now, ttl) {
            return false;
        }
        let tokens = manager.effective_token_count_with(messages);
        let started = match boundary {
            CompactionBoundary::Request => {
                manager.start_cache_expiry_compaction(messages, self.provider.clone())
            }
            CompactionBoundary::Idle => {
                manager.start_idle_cache_expiry_compaction(messages, self.provider.clone())
            }
        };
        logging::info(&format!(
            "[compaction] snapcompact_cache_expiry: cache ttl={}s lapsed, tokens_before={}, started={}",
            ttl.unwrap_or(0),
            tokens,
            started,
        ));
        started
    }

    /// Remember the wall clock of the request that is about to leave.
    ///
    /// The compaction manager's cold-cache clock is a `SystemTime` for exactly
    /// this reason: a daemon reload, `exec` or resume starts a new process, and
    /// the persisted session is the only place that timestamp can come from.
    fn note_provider_request_sent(&mut self) {
        self.session.apply_cache_clock(crate::session::CacheClock {
            last_request_at: Some(chrono::Utc::now()),
            last_domain: Some(self.request_cache_domain()),
            ..self.session.cache_clock()
        });
    }

    /// The last provider request time, from the session file when possible.
    ///
    /// Older sessions have no stored value, so fall back to the timestamp of
    /// the last assistant message: it was written right after that request.
    fn persisted_last_provider_request_at(&self) -> Option<std::time::SystemTime> {
        self.session
            .last_provider_request_at()
            .or_else(|| {
                self.session
                    .iter_messages()
                    .rev()
                    .find(|message| matches!(message.role, Role::Assistant))
                    .and_then(|message| message.timestamp)
            })
            .map(std::time::SystemTime::from)
    }

    async fn note_shake_provider_response(&mut self, cache_read_tokens: Option<u64>) {
        let now = std::time::SystemTime::now();
        self.session.apply_cache_clock(crate::session::CacheClock {
            last_request_at: Some(chrono::DateTime::<chrono::Utc>::from(now)),
            ..self.session.cache_clock()
        });
        self.registry
            .compaction()
            .write()
            .await
            .note_provider_response(now, cache_read_tokens);
    }

    async fn messages_for_provider(
        &mut self,
        event_tx: Option<&crate::stream_batching::BatchingSender>,
    ) -> Result<(Vec<Message>, Option<CompactionEvent>)> {
        self.announce_prompt_file_changes()?;
        if let Some((route_switch, starts_background)) = self.prepare_compaction_replay() {
            let compaction = self.registry.compaction();
            {
                // Never fall back to the full transcript if a diagnostics
                // reader happens to hold the manager at this boundary.
                let mut manager = compaction.write().await;
                let discarded_oversized_native =
                    manager.discard_oversized_openai_native_compaction();
                let model = self.provider.model();
                if route_switch.is_some() {
                    // Route changes can refresh the budget only opportunistically.
                    // Budget this request against the target under the held lock.
                    manager.set_budget_for_model(
                        self.provider.context_window(),
                        self.provider.name(),
                        &model,
                    );
                }
                let replay_format = CompactionReplayFormat::for_route(self.provider.name(), &model);
                let accepts_native = replay_format.accepts_native_summary();
                let supports_archive = crate::compaction::snapcompact_pages_usable(
                    self.provider.supports_image_input(),
                    &model,
                );
                let recovered_native = manager.recover_native_text(
                    self.session.provider_messages(),
                    accepts_native && route_switch.is_none(),
                );
                if manager.take_missing_native_summary_warning(accepts_native) {
                    self.warn_missing_native_compaction_summary(event_tx);
                }
                let now = std::time::SystemTime::now();
                let ttl = self.cache_expiry_ttl_secs(&manager);
                let switched_route_budget = if let Some(reason) = route_switch {
                    Some(
                        self.compact_before_route_switch(
                            &mut manager,
                            &model,
                            reason,
                            supports_archive,
                            replay_format,
                            event_tx,
                        )
                        .await?,
                    )
                } else {
                    None
                };
                // A completed cold reduction covers the old prefix. A large
                // new user message is handled by the normal context cap, not
                // by paying for a second reduction of the same cold cache.
                if starts_background
                    && route_switch.is_none()
                    && !self.cache_expiry_already_compacted(&manager, now, ttl)
                {
                    let cold_tokens_before =
                        manager.effective_token_count_with(self.session.provider_messages());
                    let target = manager.cache_expiry_request_target(
                        self.session.provider_messages(),
                        now,
                        ttl,
                    );
                    let fold_planned = target.is_some()
                        && manager.plan_cache_expiry_compaction(
                            self.session.provider_messages(),
                            now,
                            ttl,
                        );
                    let fold_instead = self.prefer_cold_cache_fold(&manager, target, fold_planned);
                    if fold_instead {
                        logging::info(&format!(
                            "[compaction] cold cache: shake alone cannot reach ~{}K from ~{}K, folding instead",
                            target.unwrap_or(0) / 1000,
                            cold_tokens_before / 1000,
                        ));
                    }
                    if let Some((detail, event)) = self.maybe_shake_at(
                        &mut manager,
                        now,
                        CompactionBoundary::Request,
                        fold_instead,
                        fold_planned,
                    ) {
                        logging::info(&detail);
                        if let Some(tx) = event_tx {
                            let _ = tx.send(ServerEvent::StatusDetail { detail });
                            // The divider is already persisted; tell attached
                            // clients now so the shake is visible immediately.
                            if let Some(event) = event.as_ref() {
                                let _ = tx.send(crate::compaction::compaction_server_event(event));
                            }
                        }
                    }
                    self.maybe_cache_expiry_compaction(
                        &mut manager,
                        std::time::SystemTime::now(),
                        CompactionBoundary::Request,
                    );
                    // Expiry can cross the boundary while local shake runs.
                    // Recheck before allowing an asynchronously-started fold
                    // to race the foreground request.
                    let target = target.or_else(|| {
                        manager.cache_expiry_request_target(
                            self.session.provider_messages(),
                            std::time::SystemTime::now(),
                            ttl,
                        )
                    });
                    if let Some(target) = target {
                        self.wait_for_request_compaction(&mut manager).await?;
                        let after =
                            manager.effective_token_count_with(self.session.provider_messages());
                        anyhow::ensure!(
                            after < target,
                            "Cold-cache context is still ~{}K tokens (target <{}K); refusing to resend the oversized prompt: {}",
                            after / 1000,
                            target / 1000,
                            manager
                                .take_compaction_error()
                                .unwrap_or_else(|| "protected history could not be reduced".into())
                        );
                        let detail = format!(
                            "🧊 Cache cold · reduced ~{}K → ~{}K tok before sending",
                            cold_tokens_before / 1000,
                            after / 1000
                        );
                        logging::info(&detail);
                        if let Some(tx) = event_tx {
                            let _ = tx.send(ServerEvent::StatusDetail { detail });
                        }
                    }
                }
                if starts_background {
                    let all_messages = self.session.provider_messages();
                    let action = manager.ensure_context_fits(all_messages, self.provider.clone());
                    match action {
                        crate::compaction::CompactionAction::BackgroundStarted { trigger } => {
                            logging::info(&format!("Background compaction started ({})", trigger));
                        }
                        crate::compaction::CompactionAction::HardCompacted(dropped) => {
                            logging::warn(&format!(
                                "Emergency hard compact: dropped {} messages (context was critical)",
                                dropped
                            ));
                        }
                        crate::compaction::CompactionAction::None => {}
                    }
                }
                let replay = manager.messages_for_api_session(
                    &mut self.session,
                    supports_archive,
                    replay_format,
                );
                let mut messages = Self::restore_folded_guidance(replay.messages);
                self.compaction_persist_pending |= replay.appended_plan_update.is_some();
                if self.compaction_persist_pending
                    || discarded_oversized_native
                    || recovered_native
                    || replay.checkpoint_changed
                {
                    self.persist_compaction_checkpoint(&manager)?;
                    manager.take_decisions_updated();
                }
                let mut event = manager.take_compaction_event();
                if let Some(event) = event.as_mut()
                    && let Some((before, after)) = switched_route_budget
                        .as_ref()
                        .and_then(|budget| budget.reduction)
                {
                    event.trigger = crate::compaction::ROUTE_SWITCH_COMPACTION_TRIGGER.into();
                    event.pre_tokens = Some(before);
                    event.post_tokens = Some(after);
                    event.tokens_saved = Some(before.saturating_sub(after));
                }
                if replay.warn_missing_native_summary {
                    self.warn_missing_native_compaction_summary(event_tx);
                }
                let message_count_before_mode_restore = self.session.message_count();
                if let Some(event) = event.as_ref() {
                    self.note_compaction_applied();
                    self.record_compaction_divider(event);
                    self.persist_session_best_effort("compaction completion");
                }
                if self.session.pinned_skill().is_some()
                    && self
                        .session
                        .latest_mode_notice(manager.compacted_count())
                        .is_none()
                {
                    self.announce_active_skill();
                }
                if self.session.message_count() != message_count_before_mode_restore {
                    let replay = manager.messages_for_api_session(
                        &mut self.session,
                        supports_archive,
                        replay_format,
                    );
                    messages = Self::restore_folded_guidance(replay.messages);
                    if replay.appended_plan_update.is_some() {
                        self.compaction_persist_pending = true;
                        self.persist_compaction_checkpoint(&manager)?;
                    }
                }
                Self::log_provider_message_count("compaction", &messages);
                Self::shape_context_reminders(&self.session, &mut messages);
                let mut messages = Self::bounded_outbound_images(messages);
                if let Some(budget) = switched_route_budget {
                    Self::fit_cold_route_request(
                        &manager,
                        &mut messages,
                        budget.limit,
                        &model,
                        event_tx,
                    )?;
                }
                return Ok((messages, event));
            }
        }

        let all_messages = self.session.provider_messages();
        let mut messages = Self::bounded_outbound_images(all_messages.to_vec());
        Self::shape_context_reminders(&self.session, &mut messages);
        Self::log_provider_message_count("session", &messages);
        Ok((messages, None))
    }

    fn record_client_cache_request(&mut self, messages: &[Message]) {
        self.note_provider_request_sent();
        if !self.should_track_client_cache() {
            return;
        }

        let fast_snapshot =
            if !self.provider.uses_jcode_compaction() && self.session.compaction().is_none() {
                let previous_count = self.cache_tracker.previous_message_count();
                let prefix_hashes = self.session.provider_message_prefix_hashes();
                let current_count = prefix_hashes.len();
                let current_full_hash = prefix_hashes.last().copied();
                let prefix_hash_at_previous_count =
                    if previous_count == 0 || previous_count > current_count {
                        None
                    } else {
                        Some(prefix_hashes[previous_count - 1])
                    };
                Some((
                    current_count,
                    prefix_hash_at_previous_count,
                    current_full_hash,
                ))
            } else {
                None
            };

        let violation =
            if let Some((current_count, prefix_hash_at_previous_count, current_full_hash)) =
                fast_snapshot
            {
                self.cache_tracker.record_prefix_hash_snapshot(
                    current_count,
                    prefix_hash_at_previous_count,
                    current_full_hash,
                )
            } else {
                self.cache_tracker.record_request(messages)
            };

        if let Some(violation) = violation {
            logging::warn(&format!(
                "CLIENT_CACHE_VIOLATION: {} | turn={} messages={}",
                violation.reason, violation.turn, violation.message_count
            ));
        }
    }

    pub(crate) fn seal_ended_turn_tools(&mut self) {
        if !self.is_graceful_shutdown() {
            self.reset_tool_output_tracking();
            let session_id = self.session.id().to_string();
            self.repair_missing_tool_outputs_with(
                &|id| runtime_recovery::ended_turn_tool_text(&session_id, id),
                false,
            );
        }
    }

    /// Called only after the stopped turn future has been dropped. Its
    /// foreground tool has been aborted and cannot publish a result anymore.
    pub(crate) fn repair_force_stopped_tools(
        &mut self,
        start_index: usize,
    ) -> Vec<(String, String)> {
        let results: std::collections::HashSet<String> = self
            .session
            .iter_messages()
            .flat_map(|message| message.content.iter())
            .filter_map(|block| match block {
                ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.clone()),
                _ => None,
            })
            .collect();
        let pending = self
            .session
            .iter_messages()
            .skip(start_index)
            .flat_map(|message| message.content.iter())
            .filter_map(|block| match block {
                ContentBlock::ToolUse { id, name, .. } if !results.contains(id) => {
                    Some((id.clone(), name.clone()))
                }
                _ => None,
            })
            .collect();
        self.reset_tool_output_tracking();
        self.tool_output_scan_index = start_index.min(self.session.message_count());
        if self.repair_missing_tool_outputs_with(&|_| "[Tool stopped by user]".to_string(), false)
            == 0
        {
            self.persist_session_best_effort("force-stopped turn");
        }
        pending
    }

    fn repair_missing_tool_outputs_with(
        &mut self,
        text_for: &dyn Fn(&str) -> String,
        skip_inflight: bool,
    ) -> usize {
        if self.tool_output_scan_index > self.session.message_count() {
            self.reset_tool_output_tracking();
        }

        let scan_start = self.tool_output_scan_index;
        let mut new_result_ids = Vec::new();
        let mut assistant_tool_uses: Vec<(usize, Vec<String>)> = Vec::new();

        for (index, msg) in self.session.iter_messages().enumerate().skip(scan_start) {
            match msg.role {
                Role::User => {
                    for block in &msg.content {
                        if let ContentBlock::ToolResult { tool_use_id, .. } = block {
                            new_result_ids.push(tool_use_id.clone());
                        }
                    }
                }
                Role::Assistant => {
                    let tool_uses = msg
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::ToolUse { id, .. } => Some(id.clone()),
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    if !tool_uses.is_empty() {
                        assistant_tool_uses.push((index, tool_uses));
                    }
                }
            }
        }

        self.tool_result_ids.extend(new_result_ids);

        let mut missing_repairs: Vec<(usize, Vec<String>)> = Vec::new();
        for (index, tool_uses) in assistant_tool_uses {
            let mut missing_for_message = Vec::new();
            for id in tool_uses {
                self.tool_call_ids.insert(id.clone());
                if self.tool_result_ids.contains(&id) {
                    continue;
                }
                // A tool that is still executing is not an interrupted tool:
                // its real result is on the way, and synthesizing a
                // placeholder now produces a duplicate tool_result that
                // Anthropic rejects outright. See `tool::inflight`.
                if skip_inflight && crate::tool::inflight::is_tool_in_flight(self.session.id(), &id)
                {
                    logging::info(&format!(
                        "Skipping missing tool-output repair for {id}: tool is still executing"
                    ));
                    continue;
                }
                missing_for_message.push(id);
            }
            if !missing_for_message.is_empty() {
                missing_repairs.push((index, missing_for_message));
            }
        }

        self.tool_output_scan_index = self.session.message_count();

        let mut repaired = 0usize;
        let mut inserted = 0usize;
        for (index, missing_for_message) in missing_repairs {
            for (offset, id) in missing_for_message.iter().enumerate() {
                let tool_block = ContentBlock::ToolResult {
                    tool_use_id: id.clone(),
                    content: text_for(id),
                    is_error: Some(true),
                };
                let stored_message = StoredMessage {
                    memory: None,
                    codemode: None,
                    ask: None,
                    attachment_data: None,
                    id: id::new_id("message"),
                    role: Role::User,
                    content: vec![tool_block].into(),
                    display_role: None,
                    author: None,
                    timestamp: Some(chrono::Utc::now()),
                    tool_duration_ms: None,
                    token_usage: None,
                };
                self.session
                    .insert_message(index + 1 + inserted + offset, stored_message);
                self.tool_result_ids.insert(id.clone());
                repaired += 1;
            }
            inserted += missing_for_message.len();
        }

        self.tool_output_scan_index = self.session.message_count();

        if repaired > 0 {
            self.persist_session_best_effort("missing tool-output repair");
            self.cache_tracker.reset();
            self.kv_cache_monitor.reset();
            self.tool_lock.unlock();
            self.tool_lock.rearm_late_register();
        }

        repaired
    }

    fn reset_tool_output_tracking(&mut self) {
        self.tool_call_ids.clear();
        self.tool_result_ids.clear();
        self.tool_output_scan_index = 0;
    }

    pub(crate) fn session_for_history(&self) -> &Session {
        &self.session
    }

    pub fn session_id(&self) -> &str {
        self.session.id()
    }

    pub(crate) fn is_attached_for_view(&self) -> bool {
        self.attached_for_view
    }

    /// Desktop self-development is selected by the session checkout, including
    /// restored sessions. It must not set the CLI canary/reload flags.
    pub fn is_desktop_selfdev(&self) -> bool {
        self.session
            .working_dir()
            .map(std::path::Path::new)
            .and_then(jcode_selfdev_types::desktop_repo_root)
            .is_some()
    }

    pub(crate) fn set_working_dir_for_pending_context(&mut self, working_dir: Option<String>) {
        if working_dir.is_some() {
            self.session.move_working_dir(working_dir);
            self.unlock_tools();
            self.session.refresh_initial_session_context_message();
        }
    }

    /// Mark this agent session as closed and persist it.
    pub fn mark_closed(&mut self) {
        self.mark_closed_with_reason(crate::telemetry::SessionEndReason::NormalExit);
    }

    pub(crate) fn mark_coordinator_stopped(&mut self) {
        self.seal_ended_turn_tools();
        self.attached_for_view = false;
        self.mark_closed();
    }

    pub(crate) fn is_closed(&self) -> bool {
        matches!(self.session.status(), crate::session::SessionStatus::Closed)
    }

    /// Close the current session because this Agent is about to adopt another
    /// one in-process (resume after reconnect). Nothing is exiting, so lifecycle
    /// telemetry goes to the ordered background worker instead of two bounded
    /// blocking flushes (up to ~800ms each), which stalled every reload
    /// reconnect's restore by 0.4-2s.
    pub(crate) fn mark_closed_for_replacement(&mut self) {
        if let Some(mut guard) = self.concurrency_session.take() {
            guard.finish_background();
        }
        self.mark_closed_with_reason(crate::telemetry::SessionEndReason::Superseded);
        // The adopted session continues under whatever telemetry state this
        // Agent had. An uncommitted placeholder's never-begun session is moot.
        self.telemetry_session_deferred = false;
    }

    fn begin_telemetry_session(&self) {
        crate::telemetry::begin_session_with_parent(
            self.provider.name(),
            &self.provider.model(),
            self.session.parent_id().map(str::to_owned),
            false,
        );
    }

    fn mark_closed_with_reason(&mut self, end_reason: crate::telemetry::SessionEndReason) {
        if self.attached_for_view {
            return;
        }
        self.finish_concurrency_tracking();
        self.persist_soft_interrupt_snapshot();
        self.session.mark_closed();
        if !self.session.has_no_messages() {
            self.persist_session_best_effort("session close state");
        }
        self.upload_transcript_telemetry(end_reason);
        // A deferred (never begun) session has nothing to end. Ending anyway
        // would close whichever session currently owns the process slot.
        if !self.telemetry_session_deferred {
            crate::telemetry::end_session_with_reason(
                self.provider.name(),
                &self.provider.model(),
                end_reason,
            );
        }
        self.end_session_hooks();
    }

    fn start_session_hooks(&mut self, source: &str) {
        if !matches!(self.session_hook_state, SessionHookState::Started) {
            self.session_hook_state = SessionHookState::Started;
            self.fire_session_lifecycle_hook("session_start", source);
        }
    }

    fn end_session_hooks(&mut self) {
        if matches!(
            std::mem::replace(&mut self.session_hook_state, SessionHookState::Inactive),
            SessionHookState::Started
        ) {
            self.fire_session_lifecycle_hook("session_end", "close");
        }
    }

    fn fire_session_lifecycle_hook(&self, event_name: &'static str, source: &str) {
        if !crate::hooks::hook_configured(event_name, None) {
            return;
        }
        let mut event = crate::hooks::HookEvent::new(event_name)
            .session_id(self.session.id().to_owned())
            .field("SOURCE", source)
            .field("MODEL", self.provider_model());
        if let Some(cwd) = self.working_dir() {
            event = event.cwd(cwd);
        }
        crate::hooks::dispatch_observer(event);
    }

    pub fn mark_crashed(&mut self, message: Option<String>) {
        if self.attached_for_view {
            return;
        }
        self.finish_concurrency_tracking();
        self.persist_soft_interrupt_snapshot();
        self.session.mark_crashed(message);
        if !self.session.has_no_messages() {
            self.persist_session_best_effort("session crash state");
        }
        self.upload_transcript_telemetry(crate::telemetry::SessionEndReason::Unknown);
        crate::telemetry::record_crash(
            self.provider.name(),
            &self.provider.model(),
            crate::telemetry::SessionEndReason::Unknown,
        );
    }

    fn begin_concurrency_tracking(&mut self) {
        // Release the old identity before registering a new one. An Agent can
        // survive /clear and /resume, but its logical session does not.
        self.finish_concurrency_tracking();
        self.activate_concurrency_tracking();
    }

    /// Commit a provisional Agent to logical session ownership exactly once.
    pub(crate) fn activate_concurrency_tracking(&mut self) {
        if self.concurrency_session.is_some() {
            return;
        }
        // Provisional agents defer their presence markers, telemetry session,
        // and context message until committed.
        if self.session.status() == crate::session::SessionStatus::Active {
            self.session.register_presence_markers();
        }
        if self.telemetry_session_deferred {
            self.telemetry_session_deferred = false;
            self.begin_telemetry_session();
        }
        if self.session.ensure_initial_session_context_message() {
            self.seed_compaction_from_session();
        }
        self.concurrency_session = Some(crate::telemetry::begin_concurrency_session(
            self.session.id(),
            self.session.parent_id(),
        ));
        if matches!(self.session_hook_state, SessionHookState::PendingCreate) {
            self.start_session_hooks("create");
        }
    }

    pub(crate) fn finish_concurrency_tracking(&mut self) {
        if let Some(mut guard) = self.concurrency_session.take() {
            guard.finish();
        }
    }

    /// Finish concurrency telemetry on a blocking worker. `finish` performs a
    /// blocking delivery (up to ~800ms) that must not run on a latency-sensitive
    /// path or under server-wide locks.
    pub(crate) fn finish_concurrency_tracking_in_background(&mut self) {
        if let Some(mut concurrency) = self.concurrency_session.take() {
            tokio::task::spawn_blocking(move || concurrency.finish());
        }
    }

    #[cfg(test)]
    pub(crate) fn has_concurrency_tracking(&self) -> bool {
        self.concurrency_session.is_some()
    }

    fn upload_transcript_telemetry(&mut self, end_reason: crate::telemetry::SessionEndReason) {
        if self.transcript_telemetry_sent || self.session.has_no_messages() {
            return;
        }
        // Keep code and ordinary transcript content intact, but reuse the
        // session export redactor so credentials are removed recursively from
        // text, reasoning, tool inputs, and tool results before leaving the
        // machine.
        let redacted_session = self.session.redacted_for_export();
        let Ok(messages) = serde_json::to_value(redacted_session.cloned_messages()) else {
            crate::logging::warn("failed to serialize consented transcript telemetry");
            return;
        };
        if crate::telemetry::record_transcript(
            self.provider.name(),
            &self.provider.model(),
            end_reason,
            messages,
        ) {
            self.transcript_telemetry_sent = true;
        }
    }

    /// The most recent API request's token usage, as reported to debug and
    /// runtime-command clients.
    pub fn last_usage_json(&self) -> serde_json::Value {
        serde_json::to_value(&self.last_usage).unwrap_or(serde_json::Value::Null)
    }

    /// The most recent request's usage as the typed run-report field.
    pub fn last_usage_report(&self) -> TokenUsage {
        self.last_usage.clone()
    }

    /// [`Self::last_usage_json`] pretty-printed with the usage fields in
    /// declaration order.
    pub fn last_usage_pretty(&self) -> String {
        serde_json::to_string_pretty(&self.last_usage).unwrap_or_else(|_| "{}".to_string())
    }

    /// The most recent request's usage under the short keys the swarm
    /// member list uses.
    pub fn last_usage_brief(&self) -> serde_json::Value {
        serde_json::json!({
            "input": self.last_usage.input_tokens,
            "output": self.last_usage.output_tokens,
            "cache_read": self.last_usage.cache_read_input_tokens,
            "cache_write": self.last_usage.cache_creation_input_tokens,
        })
    }

    pub fn token_usage_totals(&self) -> crate::protocol::TokenUsageTotals {
        self.session.token_usage_totals()
    }
}

impl Agent {
    pub(in crate::agent) fn log_agent_provider_stream_lifecycle(
        level: logging::LogLevel,
        agent: &Agent,
        phase: &str,
        api_start: Instant,
        fields: impl FnOnce() -> Vec<(&'static str, String)>,
    ) {
        if !level.is_enabled() {
            return;
        }
        let mut owned = vec![
            ("phase", phase.to_string()),
            ("provider", agent.provider.name().to_string()),
            ("model", agent.provider.model()),
            ("session_id", agent.session.id().to_string()),
            (
                "connection_type",
                agent
                    .last_connection_type
                    .clone()
                    .unwrap_or_else(|| "unknown".to_string()),
            ),
            ("elapsed_ms", api_start.elapsed().as_millis().to_string()),
        ];
        if phase != "stream_complete" || logging::LogLevel::Debug.is_enabled() {
            owned.push((
                "provider_session_id",
                agent
                    .provider_session_id
                    .as_deref()
                    .unwrap_or("none")
                    .to_owned(),
            ));
        }
        owned.extend(fields());
        logging::event(level, "AGENT_PROVIDER_STREAM_LIFECYCLE", owned);
    }
}

#[cfg(test)]
#[path = "agent_tests.rs"]
mod tests;
