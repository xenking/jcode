//! Settings that change together, handed out and taken back as one value.
//!
//! A caller that changes one setting of a group reads the group, overrides the
//! field it means, and applies the result. The session never exposes a single
//! stored field to write, so which fields make up a group stays a decision of
//! this module.

use super::{
    AgentModelOverrides, AuthorizedWorkerModel, Session, SessionImproveMode, StoredCompactionState,
    StoredSpeedSelection, WorkerModelApproval,
};
use crate::message::Role;
use chrono::{DateTime, Utc};
use jcode_message_types::WorkerSpeedStatus;
use std::sync::Arc;

/// What the user has asked the session to do on its own.
/// Cache domain known before dispatch. Unlike the usage baseline, this also
/// records attempts that failed before reporting cache usage.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RequestCacheDomain {
    pub provider: String,
    pub model: String,
    pub credential: Option<jcode_provider_core::ResolvedCredential>,
    pub account: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Autonomy {
    pub improve_mode: Option<SessionImproveMode>,
    pub autoreview_enabled: Option<bool>,
    pub autojudge_enabled: Option<bool>,
}

/// The provider request that last left, which a daemon reload must still know
/// to decide whether the prompt cache has gone cold.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CacheClock {
    pub last_request_at: Option<DateTime<Utc>>,
    pub last_domain: Option<RequestCacheDomain>,
    /// The request time a cache-expiry compaction was last made for.
    pub last_expiry_compaction_for: Option<DateTime<Utc>>,
}

/// The speed a session runs at, and the grant a worker holds for it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SpeedState {
    pub selection: Option<StoredSpeedSelection>,
    pub worker: Option<WorkerSpeedStatus>,
}

/// How hard the session thinks and how much context it may use.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Limits {
    pub reasoning_effort: Option<String>,
    pub context_cap: Option<usize>,
    /// Per-session reactive compaction trigger in tokens.
    pub compaction_threshold: Option<usize>,
}

/// Where the session sends its requests: the model, the account that serves
/// it, the API method it was reached through, and the provider's own handle
/// for resuming the conversation. The handle only makes sense for the route it
/// was issued on, so they change together.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Route {
    pub model: Option<String>,
    pub provider_key: Option<String>,
    pub route_api_method: Option<String>,
    pub provider_session_id: Option<String>,
}

/// The generated or imported title, and the one a person chose.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Titles {
    pub title: Option<String>,
    pub custom_title: Option<String>,
}

/// The directory the session works in, and the one it began in.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Workspace {
    pub working_dir: Option<String>,
    pub original_working_dir: Option<String>,
}

/// Where the session came from: the session it was forked from, and the
/// epoch of its last move between machines.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Lineage {
    pub parent_id: Option<String>,
    pub migration_epoch: u64,
}

/// Which models the session's helpers run on.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WorkerRouting {
    pub subagent_model: Option<String>,
    pub agent_model_overrides: AgentModelOverrides,
}

/// What a session needs to run as an approved swarm worker.
#[derive(Debug, Clone)]
pub struct SwarmWorkerSetup {
    pub isolation: jcode_session_types::WorkerIsolation,
    pub approval: Option<WorkerModelApproval>,
    pub speed: WorkerSpeedStatus,
    pub speed_selection: Option<StoredSpeedSelection>,
    /// A worker never keeps a root default profile, only its spawn profile.
    pub profile: Option<String>,
    pub grant: Option<jcode_session_types::SpawnGrant>,
}

/// When an imported session happened, as its source recorded it.
#[derive(Debug, Clone, Copy)]
pub struct ImportedStamps {
    pub created_at: DateTime<Utc>,
    pub updated_at: Option<DateTime<Utc>>,
}

impl Session {
    pub fn autonomy(&self) -> Autonomy {
        Autonomy {
            improve_mode: self.improve_mode,
            autoreview_enabled: self.autoreview_enabled,
            autojudge_enabled: self.autojudge_enabled,
        }
    }

    pub fn apply_autonomy(&mut self, autonomy: Autonomy) {
        self.improve_mode = autonomy.improve_mode;
        self.autoreview_enabled = autonomy.autoreview_enabled;
        self.autojudge_enabled = autonomy.autojudge_enabled;
    }

    pub fn route(&self) -> Route {
        Route {
            model: self.model.clone(),
            provider_key: self.provider_key.clone(),
            route_api_method: self.route_api_method.clone(),
            provider_session_id: self.provider_session_id.clone(),
        }
    }

    pub fn apply_route(&mut self, route: Route) {
        self.model = route.model;
        self.provider_key = route.provider_key;
        self.route_api_method = route.route_api_method;
        self.provider_session_id = route.provider_session_id;
    }

    /// Drop the provider's resume handle, so the next request sends the whole
    /// conversation.
    pub fn forget_provider_session(&mut self) {
        self.provider_session_id = None;
    }

    pub fn titles(&self) -> Titles {
        Titles {
            title: self.title.clone(),
            custom_title: self.custom_title.clone(),
        }
    }

    pub fn apply_titles(&mut self, titles: Titles) {
        self.title = titles.title;
        self.custom_title = titles.custom_title;
    }

    pub fn workspace(&self) -> Workspace {
        Workspace {
            working_dir: self.working_dir.clone(),
            original_working_dir: self.original_working_dir.clone(),
        }
    }

    pub fn apply_workspace(&mut self, workspace: Workspace) {
        self.working_dir = workspace.working_dir;
        self.original_working_dir = workspace.original_working_dir;
    }

    pub fn lineage(&self) -> Lineage {
        Lineage {
            parent_id: self.parent_id.clone(),
            migration_epoch: self.migration_epoch,
        }
    }

    pub fn apply_lineage(&mut self, lineage: Lineage) {
        self.parent_id = lineage.parent_id;
        self.migration_epoch = lineage.migration_epoch;
    }

    pub fn limits(&self) -> Limits {
        Limits {
            reasoning_effort: self.reasoning_effort.clone(),
            context_cap: self.context_cap,
            compaction_threshold: self.compaction_threshold,
        }
    }

    pub fn apply_limits(&mut self, limits: Limits) {
        self.reasoning_effort = limits.reasoning_effort;
        self.context_cap = limits.context_cap;
        self.compaction_threshold = limits.compaction_threshold;
    }

    pub fn worker_routing(&self) -> WorkerRouting {
        WorkerRouting {
            subagent_model: self.subagent_model.clone(),
            agent_model_overrides: self.agent_model_overrides.clone(),
        }
    }

    pub fn apply_worker_routing(&mut self, routing: WorkerRouting) {
        self.subagent_model = routing.subagent_model;
        self.agent_model_overrides = routing.agent_model_overrides;
    }

    pub fn cache_clock(&self) -> CacheClock {
        CacheClock {
            last_request_at: self.last_provider_request_at,
            last_domain: self.last_provider_cache_domain.clone(),
            last_expiry_compaction_for: self.last_cache_expiry_compaction_for,
        }
    }

    pub fn apply_cache_clock(&mut self, clock: CacheClock) {
        self.last_provider_request_at = clock.last_request_at;
        self.last_provider_cache_domain = clock.last_domain;
        self.last_cache_expiry_compaction_for = clock.last_expiry_compaction_for;
    }

    pub fn speed_state(&self) -> SpeedState {
        SpeedState {
            selection: self.speed_selection.clone(),
            worker: self.worker_speed.clone(),
        }
    }

    pub fn record_worker_standard_speed(&mut self, reason: &str) {
        if let Some(speed) = &mut self.worker_speed
            && speed.effective != jcode_message_types::SpeedMode::Standard
        {
            speed.effective = jcode_message_types::SpeedMode::Standard;
            speed.reason = Some(reason.into());
        }
    }

    pub fn persistent_minutes(&self) -> u16 {
        self.persistent_budgets.current()
    }

    pub fn persistent_budget_snapshot(&self) -> jcode_message_types::PersistentBudgets {
        self.persistent_budgets.clone()
    }

    pub fn set_persistent_minutes(&mut self, minutes: u16) -> anyhow::Result<()> {
        let after = self
            .iter_messages()
            .rev()
            .find_map(|message| message.timestamp);
        let next = self
            .persistent_budgets
            .changed_after(after, minutes)
            .ok_or_else(|| {
                anyhow::anyhow!("Persistent duration must be between 1 and 1440 minutes")
            })?;
        if next == self.persistent_budgets {
            return Ok(());
        }
        let previous = std::mem::replace(&mut self.persistent_budgets, next);
        if let Err(error) = self.save_prepared() {
            self.persistent_budgets = previous;
            return Err(error);
        }
        Ok(())
    }

    /// Forget the speed the user picked, so the session runs at Standard.
    pub fn clear_speed_selection(&mut self) {
        self.speed_selection = None;
    }

    pub fn apply_speed_state(&mut self, state: SpeedState) {
        self.speed_selection = state.selection;
        self.worker_speed = state.worker;
    }

    /// The session was started by an autonomous run (ambient, overnight or a
    /// swarm task) rather than by a person at a prompt.
    pub fn mark_agent_started(&mut self) {
        self.agent_started = true;
    }

    /// The session works for a coordinator. Its grant is installed separately
    /// by [`Session::enlist_swarm_worker`].
    pub fn mark_swarm_worker(&mut self) {
        self.is_swarm_worker = true;
    }

    /// Make this a swarm worker holding the approved model, speed and profile
    /// of `setup`.
    pub fn enlist_swarm_worker(&mut self, setup: SwarmWorkerSetup) {
        self.worker_model_approval = setup.approval.map(|selection| AuthorizedWorkerModel {
            worker_id: self.id.clone(),
            selection,
        });
        self.speed_selection = setup.speed_selection;
        self.worker_speed = Some(setup.speed);
        self.is_swarm_worker = true;
        self.agent_profile = setup.profile;
        self.spawn_grant = setup.grant;
        self.worker_isolation = setup.isolation;
    }

    /// Adopt `profile` (a trimmed, non-empty name) and say whether it differs
    /// from the current one.
    pub fn adopt_agent_profile(&mut self, profile: Option<String>) -> bool {
        if self.agent_profile == profile {
            return false;
        }
        self.agent_profile = profile;
        true
    }

    /// Take over the timestamps an imported session carried: it began at
    /// `created_at` and was last active at `updated_at`, or never after it began.
    pub fn restamp_imported(&mut self, stamps: ImportedStamps) {
        self.created_at = stamps.created_at;
        self.updated_at = stamps.updated_at.unwrap_or(stamps.created_at);
        self.last_active_at = stamps.updated_at.or(Some(stamps.created_at));
    }

    /// Move the session to `dir`. Once a person has spoken in it, the
    /// directory it worked in until now is kept as its original one.
    pub fn move_working_dir(&mut self, dir: Option<String>) {
        if self.original_working_dir.is_none()
            && self.working_dir != dir
            && self
                .messages
                .iter()
                .any(|message| message.role == Role::User)
        {
            self.original_working_dir = self.working_dir.clone();
        }
        self.working_dir = dir;
    }

    /// Start the usage accounting window for the turn that answers
    /// `message_id`.
    pub fn begin_model_usage_turn(&mut self, message_id: &str) {
        self.model_usage_turn_id = Some(format!("{}:{}", self.id, message_id));
    }

    /// Replace the normal system prompt of this session entirely.
    pub fn override_system_prompt(&mut self, prompt: &str) {
        self.system_prompt = Some(prompt.to_string());
    }

    /// Take a generated title unless a person has named the session (a rename
    /// or a bookmark label) or the title is already current. Returns whether
    /// the title changed. The caller persists.
    pub fn adopt_generated_title(&mut self, title: &str) -> bool {
        let named = self
            .custom_title
            .as_deref()
            .is_some_and(|custom| !custom.trim().is_empty())
            || (self.saved
                && self
                    .save_label
                    .as_deref()
                    .is_some_and(|label| !label.trim().is_empty()));
        if named || self.title.as_deref() == Some(title) {
            return false;
        }
        self.title = Some(title.to_string());
        true
    }

    /// Replace the compacted view of the conversation. The session shares it
    /// between its snapshots, so callers hand over the state itself.
    pub fn adopt_compaction(&mut self, state: Option<StoredCompactionState>) {
        self.compaction = state.map(Arc::new);
    }

    /// Note that the session's transcript changed through a user command, so
    /// listings sort it by that moment.
    pub fn touch(&mut self) {
        self.updated_at = Utc::now();
    }
}
