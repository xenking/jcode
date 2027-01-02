use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

use super::{
    AuthorizedWorkerModel, EnvSnapshot, Session, SessionImproveMode, SessionStatus,
    StoredCompactionState, StoredMemoryInjection, StoredMessage, StoredReplayEvent,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(super) struct SessionJournalMeta {
    pub(super) parent_id: Option<String>,
    pub(super) title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) custom_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) system_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) pinned_skill: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) pinned_skills: Vec<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub(super) pinned_skill_arguments: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) legacy_mode_prefix_len: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) tool_allowlist: Option<Vec<String>>,
    pub(super) updated_at: DateTime<Utc>,
    pub(super) compaction: Option<std::sync::Arc<StoredCompactionState>>,
    /// Compaction state can be several MB (OpenAI encrypted context). When it
    /// is unchanged since the previously persisted state, an entry omits it
    /// (`compaction: null`) and sets this flag so replay keeps the prior value.
    /// Repeating it in every entry overflowed the journal cap on each save and
    /// forced a full snapshot rewrite of large sessions every time.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) compaction_unchanged: bool,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::native_context::deserialize_ledger"
    )]
    pub(super) native_context: Option<std::sync::Arc<super::native_context::FoldLedger>>,
    pub(super) provider_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) model_usage_turn_id: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "jcode_session_types::UnknownSpendTotals::is_empty"
    )]
    pub(super) unknown_spend: jcode_session_types::UnknownSpendTotals,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(super) omitted_response_after: BTreeSet<String>,
    pub(super) provider_key: Option<String>,
    #[serde(default)]
    pub(super) route_api_method: Option<String>,
    /// Old journals did not record account routes. Distinguish those entries
    /// from a new entry explicitly clearing the route to `None`.
    #[serde(default)]
    pub(super) route_api_method_present: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) allow_account_failover: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) allow_model_fallback: bool,
    pub(super) model: Option<String>,
    #[serde(default)]
    pub(super) reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) speed_selection: Option<super::StoredSpeedSelection>,
    #[serde(
        default,
        skip_serializing_if = "jcode_message_types::PersistentBudgets::is_empty"
    )]
    pub(super) persistent_budgets: jcode_message_types::PersistentBudgets,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) worker_speed: Option<jcode_message_types::WorkerSpeedStatus>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) is_swarm_worker: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) agent_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) spawn_grant: Option<jcode_session_types::SpawnGrant>,
    #[serde(default)]
    pub(super) worker_isolation: jcode_session_types::WorkerIsolation,
    #[serde(
        default,
        skip_serializing_if = "jcode_session_types::SpawnUsage::is_empty"
    )]
    pub(super) spawn_usage: jcode_session_types::SpawnUsage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) worker_model_approval: Option<AuthorizedWorkerModel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) context_cap: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) compaction_threshold: Option<usize>,
    pub(super) subagent_model: Option<String>,
    #[serde(default)]
    pub(super) routed_key_account: Option<String>,
    #[serde(default)]
    pub(super) agent_model_overrides: super::AgentModelOverrides,
    pub(super) improve_mode: Option<SessionImproveMode>,
    pub(super) autoreview_enabled: Option<bool>,
    pub(super) autojudge_enabled: Option<bool>,
    pub(super) is_canary: bool,
    pub(super) testing_build: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) runtime: Option<String>,
    pub(super) working_dir: Option<String>,
    #[serde(default)]
    pub(super) original_working_dir: Option<String>,
    pub(super) short_name: Option<String>,
    pub(super) status: SessionStatus,
    pub(super) last_pid: Option<u32>,
    pub(super) last_active_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) last_provider_request_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) last_provider_cache_domain: Option<crate::session::RequestCacheDomain>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) last_cache_expiry_compaction_for: Option<DateTime<Utc>>,
    pub(super) is_debug: bool,
    /// `/btw` side-question forks stay off the session list until promoted.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) hidden: bool,
    pub(super) saved: bool,
    pub(super) save_label: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct SessionJournalEntry {
    pub(super) meta: SessionJournalMeta,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) append_messages: Vec<StoredMessage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) append_env_snapshots: Vec<EnvSnapshot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) append_memory_injections: Vec<StoredMemoryInjection>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) append_replay_events: Vec<StoredReplayEvent>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum PersistVectorMode {
    #[default]
    Clean,
    Append,
    Full,
}

impl PersistVectorMode {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::Append => "append",
            Self::Full => "full",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct SessionPersistState {
    pub(super) snapshot_exists: bool,
    pub(super) relay_version: Option<super::prewarm_store::Fingerprint>,
    pub(super) messages_len: usize,
    pub(super) env_snapshots_len: usize,
    pub(super) memory_injections_len: usize,
    pub(super) replay_events_len: usize,
    pub(super) messages_mode: PersistVectorMode,
    pub(super) env_snapshots_mode: PersistVectorMode,
    pub(super) memory_injections_mode: PersistVectorMode,
    pub(super) replay_events_mode: PersistVectorMode,
    pub(super) last_meta: Option<SessionJournalMeta>,
    /// Set on remote-client stubs whose transcript was never loaded or was
    /// stripped. The server owns that transcript, so a snapshot written from
    /// the stub would replace it with nothing. Survives `reset_persist_state`.
    pub(super) transcript_stripped: bool,
}

impl Session {
    pub(super) fn journal_meta(&self) -> SessionJournalMeta {
        SessionJournalMeta {
            parent_id: self.parent_id.clone(),
            title: self.title.clone(),
            custom_title: self.custom_title.clone(),
            system_prompt: self.system_prompt.clone(),
            pinned_skill: self.pinned_skill.clone(),
            pinned_skills: self.pinned_skills.clone(),
            pinned_skill_arguments: self.pinned_skill_arguments.clone(),
            legacy_mode_prefix_len: self.legacy_mode_prefix_len,
            tool_allowlist: self.tool_allowlist.clone(),
            updated_at: self.updated_at,
            compaction: self.compaction.clone(),
            compaction_unchanged: false,
            native_context: self.native_context.clone(),
            provider_session_id: self.provider_session_id.clone(),
            model_usage_turn_id: self.model_usage_turn_id.clone(),
            unknown_spend: self.unknown_spend,
            omitted_response_after: self.omitted_response_after.clone(),
            provider_key: self.provider_key.clone(),
            route_api_method: self.route_api_method.clone(),
            route_api_method_present: true,
            allow_account_failover: self.allow_account_failover,
            allow_model_fallback: self.allow_model_fallback,
            model: self.model.clone(),
            reasoning_effort: self.reasoning_effort.clone(),
            speed_selection: self.speed_selection.clone(),
            persistent_budgets: self.persistent_budgets.clone(),
            worker_speed: self.worker_speed.clone(),
            is_swarm_worker: self.is_swarm_worker,
            worker_model_approval: self.worker_model_approval.clone(),
            context_cap: self.context_cap,
            compaction_threshold: self.compaction_threshold,
            subagent_model: self.subagent_model.clone(),
            routed_key_account: self.routed_key_account.clone(),
            agent_model_overrides: self.agent_model_overrides.clone(),
            agent_profile: self.agent_profile.clone(),
            spawn_grant: self.spawn_grant.clone(),
            worker_isolation: self.worker_isolation,
            spawn_usage: self.spawn_usage,
            improve_mode: self.improve_mode,
            autoreview_enabled: self.autoreview_enabled,
            autojudge_enabled: self.autojudge_enabled,
            is_canary: self.is_canary,
            testing_build: self.testing_build.clone(),
            runtime: self.runtime.clone(),
            working_dir: self.working_dir.clone(),
            original_working_dir: self.original_working_dir.clone(),
            short_name: self.short_name.clone(),
            status: self.status.clone(),
            last_pid: self.last_pid,
            last_active_at: self.last_active_at,
            last_provider_request_at: self.last_provider_request_at,
            last_provider_cache_domain: self.last_provider_cache_domain.clone(),
            last_cache_expiry_compaction_for: self.last_cache_expiry_compaction_for,
            is_debug: self.is_debug,
            hidden: self.hidden,
            saved: self.saved,
            save_label: self.save_label.clone(),
        }
    }

    pub(super) fn reset_persist_state(&mut self, snapshot_exists: bool) {
        self.persist_state = SessionPersistState {
            snapshot_exists,
            relay_version: (snapshot_exists
                && !self.externally_stored
                && self.has_serverless_route())
            .then(|| super::prewarm_store::fingerprint(&self.id))
            .flatten(),
            messages_len: self.messages.len(),
            env_snapshots_len: self.env_snapshots.len(),
            memory_injections_len: self.memory_injections.len(),
            replay_events_len: self.replay_events.len(),
            messages_mode: PersistVectorMode::Clean,
            env_snapshots_mode: PersistVectorMode::Clean,
            memory_injections_mode: PersistVectorMode::Clean,
            replay_events_mode: PersistVectorMode::Clean,
            last_meta: Some(self.journal_meta()),
            transcript_stripped: self.persist_state.transcript_stripped,
        };
    }

    pub(super) fn apply_journal_meta(&mut self, meta: SessionJournalMeta) {
        self.parent_id = meta.parent_id;
        self.title = meta.title;
        self.custom_title = meta.custom_title;
        self.system_prompt = meta.system_prompt;
        self.pinned_skill = meta.pinned_skill;
        self.pinned_skills = meta.pinned_skills;
        self.pinned_skill_arguments = meta.pinned_skill_arguments;
        self.legacy_mode_prefix_len = meta.legacy_mode_prefix_len;
        self.tool_allowlist = meta.tool_allowlist;
        self.updated_at = meta.updated_at;
        if !meta.compaction_unchanged {
            self.compaction = meta.compaction;
        }
        if let Some(ledger) = meta.native_context {
            self.native_context = Some(ledger);
        }
        self.provider_session_id = meta.provider_session_id;
        self.model_usage_turn_id = meta.model_usage_turn_id;
        self.unknown_spend = meta.unknown_spend;
        self.omitted_response_after
            .extend(meta.omitted_response_after);
        self.provider_key = meta.provider_key;
        if meta.route_api_method_present {
            self.route_api_method = meta.route_api_method;
            self.allow_account_failover = meta.allow_account_failover;
            self.allow_model_fallback = meta.allow_model_fallback;
        }
        self.model = meta.model;
        self.normalize_placeholder_model();
        self.reasoning_effort = meta.reasoning_effort;
        self.speed_selection = meta.speed_selection;
        self.persistent_budgets = meta.persistent_budgets;
        self.worker_speed = meta.worker_speed;
        self.is_swarm_worker = meta.is_swarm_worker;
        self.worker_model_approval = meta.worker_model_approval;
        self.context_cap = meta.context_cap;
        self.compaction_threshold = meta.compaction_threshold;
        self.subagent_model = meta.subagent_model;
        self.routed_key_account = meta.routed_key_account;
        self.agent_model_overrides = meta.agent_model_overrides;
        self.agent_profile = meta.agent_profile;
        self.spawn_grant = meta.spawn_grant;
        self.worker_isolation = meta.worker_isolation;
        self.spawn_usage = meta.spawn_usage;
        self.improve_mode = meta.improve_mode;
        self.autoreview_enabled = meta.autoreview_enabled;
        self.autojudge_enabled = meta.autojudge_enabled;
        self.is_canary = meta.is_canary;
        self.testing_build = meta.testing_build;
        if meta.runtime.is_some() {
            self.runtime = meta.runtime;
        }
        self.working_dir = meta.working_dir;
        self.original_working_dir = meta.original_working_dir;
        self.short_name = meta.short_name;
        self.status = meta.status;
        self.last_pid = meta.last_pid;
        self.last_active_at = meta.last_active_at;
        self.last_provider_request_at = meta
            .last_provider_request_at
            .or(self.last_provider_request_at);
        if let Some(domain) = meta.last_provider_cache_domain {
            self.last_provider_cache_domain = Some(domain);
        }
        self.last_cache_expiry_compaction_for = meta
            .last_cache_expiry_compaction_for
            .or(self.last_cache_expiry_compaction_for);
        self.is_debug = meta.is_debug;
        self.hidden = meta.hidden;
        self.saved = meta.saved;
        self.save_label = meta.save_label;
        self.mark_memory_profile_dirty();
    }
}

pub(super) fn metadata_requires_snapshot(
    prev: &SessionJournalMeta,
    current: &SessionJournalMeta,
) -> bool {
    prev.parent_id != current.parent_id
        || prev.title != current.title
        || prev.custom_title != current.custom_title
        || prev.system_prompt != current.system_prompt
        || prev.pinned_skill != current.pinned_skill
        || prev.pinned_skills != current.pinned_skills
        || prev.pinned_skill_arguments != current.pinned_skill_arguments
        || prev.legacy_mode_prefix_len != current.legacy_mode_prefix_len
        || prev.tool_allowlist != current.tool_allowlist
        || prev.omitted_response_after != current.omitted_response_after
        || prev.provider_key != current.provider_key
        || prev.route_api_method != current.route_api_method
        || prev.allow_account_failover != current.allow_account_failover
        || prev.allow_model_fallback != current.allow_model_fallback
        || prev.reasoning_effort != current.reasoning_effort
        || prev.speed_selection != current.speed_selection
        || prev.persistent_budgets != current.persistent_budgets
        || prev.worker_speed != current.worker_speed
        || prev.is_swarm_worker != current.is_swarm_worker
        || prev.agent_profile != current.agent_profile
        || prev.spawn_grant != current.spawn_grant
        || prev.worker_isolation != current.worker_isolation
        || prev.worker_model_approval != current.worker_model_approval
        || prev.context_cap != current.context_cap
        || prev.compaction_threshold != current.compaction_threshold
        || prev.subagent_model != current.subagent_model
        || prev.routed_key_account != current.routed_key_account
        || prev.agent_model_overrides != current.agent_model_overrides
        || prev.improve_mode != current.improve_mode
        || prev.autoreview_enabled != current.autoreview_enabled
        || prev.autojudge_enabled != current.autojudge_enabled
        || prev.is_canary != current.is_canary
        || prev.testing_build != current.testing_build
        || prev.runtime != current.runtime
        || prev.working_dir != current.working_dir
        || prev.original_working_dir != current.original_working_dir
        || prev.short_name != current.short_name
        || prev.status != current.status
        || prev.is_debug != current.is_debug
        || prev.hidden != current.hidden
        || prev.saved != current.saved
        || prev.save_label != current.save_label
}
