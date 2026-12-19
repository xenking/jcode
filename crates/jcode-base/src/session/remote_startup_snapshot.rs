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
