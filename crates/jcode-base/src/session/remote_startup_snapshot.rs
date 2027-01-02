use super::*;

#[derive(Debug, Deserialize)]
pub(super) struct RemoteStartupSessionSnapshot {
    #[serde(default)]
    pub(super) unknown_spend: jcode_session_types::UnknownSpendTotals,
    pub(super) id: String,
    #[serde(default)]
    pub(super) created_from_phone: bool,
    #[serde(default)]
    pub(super) parent_id: Option<String>,
    #[serde(default)]
    pub(super) title: Option<String>,
    #[serde(default)]
    pub(super) custom_title: Option<String>,
    #[serde(default)]
    pub(super) system_prompt: Option<String>,
    #[serde(default)]
    pub(super) pinned_skill: Option<String>,
    #[serde(default)]
    pub(super) pinned_skills: Vec<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub(super) pinned_skill_arguments: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub(super) legacy_mode_prefix_len: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) tool_allowlist: Option<Vec<String>>,
    pub(super) created_at: DateTime<Utc>,
    pub(super) updated_at: DateTime<Utc>,
    #[serde(default, deserialize_with = "parallel_messages::deserialize")]
    pub(super) messages: Vec<StoredMessage>,
    #[serde(default)]
    pub(super) replay_events: Vec<StoredReplayEvent>,
    #[serde(default)]
    pub(super) omitted_response_after: BTreeSet<String>,
    #[serde(default)]
    pub(super) compaction: Option<std::sync::Arc<StoredCompactionState>>,
    #[serde(default)]
    pub(super) provider_session_id: Option<String>,
    #[serde(default)]
    pub(super) provider_key: Option<String>,
    #[serde(default)]
    pub(super) model: Option<String>,
    #[serde(default)]
    pub(super) route_api_method: Option<String>,
    #[serde(default)]
    pub(super) allow_account_failover: bool,
    #[serde(default)]
    pub(super) allow_model_fallback: bool,
    #[serde(default)]
    pub(super) reasoning_effort: Option<String>,
    #[serde(default)]
    pub(super) speed_selection: Option<StoredSpeedSelection>,
    #[serde(default)]
    pub(super) persistent_budgets: jcode_message_types::PersistentBudgets,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) worker_speed: Option<jcode_message_types::WorkerSpeedStatus>,
    #[serde(default)]
    pub(super) is_swarm_worker: bool,
    #[serde(default)]
    pub(super) agent_started: bool,
    #[serde(default)]
    pub(super) worker_model_approval: Option<AuthorizedWorkerModel>,
    #[serde(default)]
    pub(super) context_cap: Option<usize>,
    #[serde(default)]
    pub(super) compaction_threshold: Option<usize>,
    #[serde(default)]
    pub(super) subagent_model: Option<String>,
    pub(super) routed_key_account: Option<String>,
    #[serde(default)]
    pub(super) agent_model_overrides: AgentModelOverrides,
    #[serde(default)]
    pub(super) agent_profile: Option<String>,
    #[serde(default)]
    pub(super) spawn_grant: Option<jcode_session_types::SpawnGrant>,
    #[serde(default)]
    pub(super) worker_isolation: jcode_session_types::WorkerIsolation,
    #[serde(default)]
    pub(super) spawn_usage: jcode_session_types::SpawnUsage,
    #[serde(default)]
    pub(super) improve_mode: Option<SessionImproveMode>,
    #[serde(default)]
    pub(super) autoreview_enabled: Option<bool>,
    #[serde(default)]
    pub(super) autojudge_enabled: Option<bool>,
    #[serde(default)]
    pub(super) is_canary: bool,
    #[serde(default)]
    pub(super) testing_build: Option<String>,
    #[serde(default)]
    pub(super) runtime: Option<String>,
    #[serde(default)]
    pub(super) working_dir: Option<String>,
    #[serde(default)]
    pub(super) original_working_dir: Option<String>,
    #[serde(default)]
    pub(super) short_name: Option<String>,
    #[serde(default)]
    pub(super) status: SessionStatus,
    #[serde(default)]
    pub(super) last_pid: Option<u32>,
    #[serde(default)]
    pub(super) last_active_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub(super) is_debug: bool,
    #[serde(default)]
    pub(super) hidden: bool,
    #[serde(default)]
    pub(super) side_question_message_start: Option<usize>,
    #[serde(default)]
    pub(super) saved: bool,
    #[serde(default)]
    pub(super) save_label: Option<String>,
}

impl Session {
    /// Keep only the client's metadata stub after rendering local history or
    /// saving authoritative metadata. The server owns the transcript. Release
    /// the backing allocations too, since the stub will not refill them.
    pub fn strip_transcript_for_remote_client(&mut self) {
        self.messages = Vec::new();
        self.compaction = None;
        self.native_context = None;
        self.native_context_revision = native_context::new_revision();
        self.env_snapshots = Vec::new();
        self.memory_injections = Vec::new();
        self.replay_events = Vec::new();
        self.rebuild_memory_profile_cache();
        self.reset_provider_messages_cache();
        self.reset_persist_state(true);
        self.persist_state.transcript_stripped = true;
    }

    pub(super) fn session_from_remote_startup_snapshot(
        snapshot: RemoteStartupSessionSnapshot,
    ) -> Self {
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
        session.persistent_budgets = snapshot.persistent_budgets;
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
}
