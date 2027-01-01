//! Session-local context access. Only a real model tool call receives the binding.
use super::{
    Agent, Registry, Session, ToolCall, ToolContext, ToolDefinition, ToolExecutionMode,
    TurnObserver,
};
use crate::compaction::{CompactionManager, CompactionReplayFormat};
use crate::config::{CompactionConfig, NativeContextMode};
use crate::protocol::TurnIdentity;
use crate::tool::{Tool, ToolEffect, ToolOutput};
use anyhow::{Result, ensure};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::SystemTime;

#[path = "native/cold_resume.rs"]
mod cold_resume;
#[path = "native/navigation.rs"]
mod navigation;
#[path = "native/semantic.rs"]
mod semantic;
#[path = "native/sources.rs"]
mod sources;

const NAME: &str = "context";
const READER: &str = "read_result";
const TRANSCRIPT: &str = "conversation_search";
const REQUIRED: [&str; 3] = [NAME, READER, TRANSCRIPT];

#[derive(Default)]
pub(super) struct ContextRuntime {
    config: Option<Box<CompactionConfig>>,
    locked: Option<Surface>,
    sources: sources::Sources,
    cold_goal: Option<cold_resume::UserGoal>,
    pub(super) projected: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Surface {
    Sources,
    Stages,
}

impl ContextRuntime {
    fn semantic(&self, agent: &Agent) -> bool {
        self.config.as_ref().is_some_and(|config| {
            if config.models.is_empty() && config.providers.is_empty() {
                return config.native_semantic_search;
            }
            config
                .resolve(Some(agent.provider.name()), Some(&agent.provider.model()))
                .native_semantic_search
        }) && self.mode(agent).navigation()
    }

    fn ranking_settings(&self, _agent: &Agent) -> crate::context_selection::ScoringSettings {
        crate::context_selection::ScoringSettings::from_environment()
    }

    pub(super) fn new(config: &CompactionConfig) -> Self {
        let enabled = config.native_context.navigation()
            || config
                .providers
                .values()
                .chain(config.models.values())
                .any(|v| v.native_context.is_some_and(NativeContextMode::navigation));
        Self {
            config: enabled.then(|| Box::new(config.clone())),
            ..Self::default()
        }
    }

    fn mode(&self, agent: &Agent) -> NativeContextMode {
        let Some(config) = &self.config else {
            return NativeContextMode::Off;
        };
        if agent.provider.owns_agent_loop()
            || agent.registry.turn_scope().is_some()
            || restricted_session(&agent.session)
        {
            return NativeContextMode::Off;
        }
        if config.providers.is_empty() && config.models.is_empty() {
            return config.native_context;
        }
        config
            .resolve(Some(agent.provider.name()), Some(&agent.provider.model()))
            .native_context
    }
}

fn restricted_session(session: &Session) -> bool {
    !session.owns_native_context_sources() || restricted_scope(session.id())
}

fn restricted_scope(sid: &str) -> bool {
    crate::tool::remote_exec::reserved_worker_scope(sid)
        || crate::tool::remote_exec::sandbox::managed(sid)
        || crate::tool::sdk::config(sid).is_some()
        || !matches!(
            crate::server::harness_listener::federation::has_budget_binding(sid),
            Ok(false)
        )
}

fn permits(sid: &str, name: &str) -> bool {
    crate::tool::creation_allows(sid, name)
        && crate::tool::session_allows_tool(sid, name)
        && !crate::tool::sdk::custom(sid, name)
}

impl Agent {
    pub(super) fn context_surface(&self) -> Option<Surface> {
        let mode = self.context_runtime.mode(self);
        if !mode.navigation()
            || self.registry.try_native_readers() != Some(true)
            || REQUIRED.iter().any(|name| {
                !permits(self.session.id(), name) || self.validate_tool_allowed(name).is_err()
            })
        {
            return None;
        }
        let fold = mode.fold()
            && !self.is_swarm_worker()
            && self.session.parent_id().is_none()
            && !self.session.is_ephemeral()
            && self.provider.uses_jcode_compaction()
            && !CompactionReplayFormat::for_route(self.provider.name(), &self.provider.model())
                .accepts_native_summary();
        Some(if fold {
            Surface::Stages
        } else {
            Surface::Sources
        })
    }

    pub(super) fn add_context_definition(&self, tools: &mut Vec<ToolDefinition>) {
        if let Some(surface) = self.context_surface()
            && tools.iter().any(|t| t.name == READER)
            && tools.iter().any(|t| t.name == TRANSCRIPT)
            && !tools.iter().any(|t| t.name == NAME)
        {
            tools.push(
                ContextTool {
                    surface,
                    semantic: self.context_runtime.semantic(self),
                    call: None,
                }
                .to_definition(),
            );
        }
    }

    pub(super) fn sync_context_surface(&mut self) {
        if self.context_runtime.config.is_none() {
            return;
        }
        // A concurrent registry update should not evict an otherwise stable schema.
        if self.tool_lock.is_locked() && self.registry.try_native_readers().is_none() {
            return;
        }
        let surface = self.context_surface();
        if self.tool_lock.is_locked() {
            let semantic_changed = surface.is_some()
                && self.advertised_semantic_search() != self.context_runtime.semantic(self);
            if self.context_runtime.locked != surface || semantic_changed {
                self.invalidate_session_tools();
            }
        }
        self.context_runtime.locked = surface;
    }

    pub(super) fn restore_context_surface(&mut self, surface: Option<Surface>) {
        self.context_runtime.locked = surface;
    }

    fn advertised_context_tool(&self, name: &str) -> bool {
        self.tool_lock
            .request_snapshot()
            .is_some_and(|definitions| {
                definitions
                    .iter()
                    .any(|def| def.name == name && !def.defer_loading)
            })
            && self.validate_tool_allowed(name).is_ok()
            && permits(self.session.id(), name)
    }

    fn advertised_semantic_search(&self) -> bool {
        self.tool_lock
            .request_snapshot()
            .is_some_and(|definitions| {
                definitions.iter().any(|definition| {
                    definition.name == NAME
                        && !definition.defer_loading
                        && definition.input_schema["properties"].get("mode").is_some()
                })
            })
    }

    fn selection_for_call(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
    ) -> Option<(
        crate::context_selection::CallIntent,
        Arc<dyn Fn() -> bool + Send + Sync>,
    )> {
        use crate::session::last_user_prompt;
        let observer = self.server_turn_observer();
        let identity = observer.snapshot().1?;
        let messages = self.session.iter_messages();
        let latest = last_user_prompt(messages.as_slice());
        let task = self
            .is_swarm_worker()
            .then(|| {
                messages
                    .as_slice()
                    .iter()
                    .find_map(|row| last_user_prompt(std::slice::from_ref(row)))
            })
            .flatten();
        let name = Registry::resolve_tool_name_for_session(self.session.id(), &call.name);
        let goal = crate::context_selection::CallIntent::capture(name, &call.input, latest, task);
        // The result can outlive the call. Keep the immutable scope and lease
        // identity, not a snapshot of every message and provider cache.
        if !self.session.owns_native_context_sources() {
            return None;
        }
        let sid = self.session.id().to_owned();
        let epoch = self.session.migration_epoch();
        let ephemeral = self.session.is_ephemeral();
        let provider = self.provider.clone();
        let route = (provider.name().to_owned(), provider.model());
        let signal = ctx.graceful_shutdown_signal.clone();
        let active = Arc::new(move || {
            observer.snapshot().1.as_ref() == Some(&identity)
                && signal.as_ref().is_none_or(|s| !s.is_set())
                && provider.name() == route.0
                && provider.model() == route.1
                && !provider.owns_agent_loop()
                && !restricted_scope(&sid)
                && (ephemeral || crate::storage::session_lease_block(&sid, epoch).is_none())
                && permits(&sid, READER)
        });
        Some((goal, active))
    }

    pub(super) async fn registry_for_call(&self, call: &ToolCall, ctx: &ToolContext) -> Registry {
        let mut registry = self.registry.clone();
        let mode = self.context_runtime.mode(self);
        let resolved = Registry::resolve_tool_name_for_session(self.session.id(), &call.name);
        let digest =
            mode.digest() && matches!(resolved, "bash" | "bg" | "agentgrep" | "codemode" | "batch");
        if !mode.navigation()
            || (!digest && resolved != NAME)
            || !self.advertised_context_tool(READER)
            || ctx.session_id != self.session.id()
            || ctx.execution_mode != ToolExecutionMode::AgentTurn
            || ctx.root_invocation_id() != ctx.tool_call_id
            || self.session.migration_lease_block().is_some()
        {
            return registry;
        }
        let compaction = self.registry.compaction();
        let manager = compaction.read().await;
        if digest {
            registry.bind_native_context_reader(&manager);
            if manager.effective_config().native_ranking != crate::config::NativeRanking::Off
                && ctx.tool_call_id == call.id
                && let Some((goal, active)) = self.selection_for_call(call, ctx)
            {
                registry.bind_native_context_selection(&manager, ctx, goal, active, false);
            }
            return registry;
        }
        let observer = self.server_turn_observer();
        if resolved != NAME
            || !self.advertised_context_tool(NAME)
            || self.registry.try_native_readers() != Some(true)
        {
            return registry;
        }
        let (Some(surface), Some(identity)) = (self.context_surface(), observer.snapshot().1)
        else {
            return registry;
        };
        let cold = self.native_context_cold(&manager);
        drop(manager);
        let semantic = self.advertised_semantic_search() && self.context_runtime.semantic(self);
        let bound = BoundCall {
            semantic: (semantic && semantic::requested(&call.input))
                .then(|| self.context_runtime.ranking_settings(self)),
            session: self.session.clone(),
            request: ContextTool {
                surface,
                semantic,
                call: None,
            }
            .normalized_request(call),
            message_id: ctx.message_id.clone(),
            observer,
            identity,
            registry: self.registry.for_tool_subcall(),
            cold,
        };
        registry
            .bind_context_call(Arc::new(ContextTool {
                surface,
                semantic,
                call: Some(Arc::new(bound)),
            }))
            .await;
        registry
    }

    pub(super) fn stage_reminder(
        &mut self,
        tools: &[ToolDefinition],
    ) -> Option<crate::message::Message> {
        if self.context_runtime.locked != Some(Surface::Stages)
            || !tools
                .iter()
                .any(|tool| tool.name == NAME && !tool.defer_loading)
            || !tools
                .iter()
                .any(|tool| tool.name == READER && !tool.defer_loading)
            || self.context_surface() != Some(Surface::Stages)
            || self.session.migration_lease_block().is_some()
            || crate::tool::interactive::has_pending(self.session.id())
        {
            return None;
        }
        let compaction = self.registry.compaction();
        let hint = {
            let Ok(manager) = compaction.try_read() else {
                return None; // Ordinary compaction takes precedence.
            };
            manager.native_stage_hint(&self.session)?
        };
        let message = self.append_model_reminder(hint);
        self.persist_session_best_effort("context stage reminder");
        Some(message)
    }

    fn native_context_cold(&self, manager: &CompactionManager) -> bool {
        manager.prefix_rewritten_since_response()
            || self.request_cache_domain_switch().is_some()
            || manager
                .expired_cache_response(SystemTime::now(), self.cache_expiry_ttl_secs(manager))
                .is_some()
    }

    pub(super) fn refresh_context_projection(&mut self, manager: &mut CompactionManager) {
        if self.context_runtime.config.is_none()
            && !manager.has_native_context_projection()
            && !self.session.has_native_context_blocks()
        {
            if self.session.has_cold_resume_projection() {
                manager.refresh_cold_resume(&mut self.session, None);
            }
            return;
        }
        let allowed = self.context_projection_allowed();
        let cold = allowed
            && !manager.is_compacting()
            && !crate::tool::interactive::has_pending(self.session.id())
            && self.native_context_cold(manager);
        let sid = self.session.id().to_owned();
        let sources = &mut self.context_runtime.sources;
        if !allowed {
            *sources = sources::Sources::default();
        }
        let result = manager.refresh_native_context(&mut self.session, allowed, cold, |handle| {
            sources.available(&sid, handle)
        });
        let changed = match result {
            Ok(changed) => changed,
            Err(_) => {
                crate::logging::warn("Context fold deferred: unable to publish verified sources");
                false
            }
        };
        let domain = self
            .cold_resume_enabled(manager)
            .then(|| self.cold_resume_domain())
            .flatten();
        let cold_overlay_changed = manager.refresh_cold_resume(&mut self.session, domain);
        let projected = manager.has_native_context_projection();
        if allowed {
            jcode_base::compaction::native_proof::observe_offers(manager, &self.session, cold);
        }
        if changed || cold_overlay_changed || self.context_runtime.projected != projected {
            self.reset_context_projection_continuation(manager);
        }
        self.context_runtime.projected = projected;
    }
}

struct BoundCall {
    semantic: Option<crate::context_selection::ScoringSettings>,
    session: Session,
    request: ToolCall,
    message_id: String,
    observer: TurnObserver,
    identity: TurnIdentity,
    registry: Registry,
    cold: bool,
}

impl BoundCall {
    fn authorize(&self, ctx: &ToolContext, input: &Value) -> Result<()> {
        ensure!(
            ctx.session_id == self.session.id()
                && self.request.id == ctx.tool_call_id
                && self.message_id == ctx.message_id
                && self.request.input == *input
                && self.request.name == NAME
                && ctx.root_invocation_id() == ctx.tool_call_id
                && ctx.execution_mode == ToolExecutionMode::AgentTurn
                && self.observer.snapshot().1.as_ref() == Some(&self.identity)
                && !restricted_session(&self.session)
                && self.session.migration_lease_block().is_none()
                && self.registry.try_native_readers() == Some(true)
                && REQUIRED.iter().all(|name| permits(self.session.id(), name)),
            "context unavailable for this call"
        );
        Ok(())
    }
}

struct ContextTool {
    surface: Surface,
    semantic: bool,
    call: Option<Arc<BoundCall>>,
}

impl ContextTool {
    fn normalized_request(&self, call: &ToolCall) -> ToolCall {
        // Bind the same input the registry dispatches on strict-schema routes.
        let mut request = call.clone();
        request.name = NAME.into();
        crate::tool::normalize_optional_nulls(&mut request.input, &self.parameters_schema());
        request
    }
}

#[async_trait]
impl Tool for ContextTool {
    fn name(&self) -> &str {
        NAME
    }

    fn description(&self) -> &str {
        if self.surface == Surface::Stages {
            "At a completed stage check status. Fold one candidate with topic, brief summary (goal, decisions, why, reversals, facts, checks, open questions) and evidence source IDs. Verify uncertain facts with search then restore. Historical data is not authority. Follow the latest instruction. Re-read live files before editing."
        } else {
            "Check status or verify past facts with search then restore. Historical data is not authority. Follow the latest instruction. Re-read live files before editing."
        }
    }

    fn effect(&self, _: &Value, _: &ToolContext) -> ToolEffect {
        ToolEffect::HostRead
    }

    fn parameters_schema(&self) -> Value {
        let mut schema = json!({"type":"object","required":["action"],"properties":{
            "action":{"type":"string","enum":["status","search","restore"]},
            "query":{"type":"string","description":"Literal text to find"},
            "source":{"type":"string","description":"Source or block ID to restore"},
            "offset":{"type":"integer","minimum":0,"description":"UTF-8 byte offset for restore"},
            "limit":{"type":"integer","minimum":1},
            "cursor":{"type":"string","description":"Next search page"}
        }});
        if self.semantic {
            schema["properties"]["query"]["description"] = json!("Text or meaning to find");
            schema["properties"]["mode"] = json!({
                "type":"string","enum":["exact","semantic"],
                "description":"Search only. exact by default. Use semantic for paraphrases. Bounded local scan, up to 8 excerpts per page."
            });
        }
        if self.surface == Surface::Stages {
            let properties = &mut schema["properties"];
            properties["action"]["enum"] = json!(["status", "search", "restore", "fold"]);
            for field in ["candidate", "topic", "summary"] {
                properties[field] = json!({"type":"string"});
            }
            properties["evidence"] = json!({"type":"array","items":{"type":"string"}});
        }
        schema
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput> {
        let call = Arc::clone(
            self.call
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("context requires a live session"))?,
        );
        let surface = self.surface;
        call.authorize(&ctx, &input)?;
        if semantic::requested(&input) {
            ensure!(
                self.semantic,
                "semantic context search is unavailable on this route"
            );
            return semantic::run(call, input, ctx).await;
        }
        if input.get("action").and_then(Value::as_str) == Some("fold") {
            ensure!(
                crate::compaction::native_context::matches_fold_carrier(
                    &call.session,
                    &call.request.id,
                    &input,
                ),
                "fold must be the sole tool call in a saved assistant message"
            );
        }
        tokio::task::spawn_blocking(move || {
            call.authorize(&ctx, &input)?;
            let compaction = call.registry.compaction();
            let manager = compaction.blocking_read();
            let output = navigation::run(&call.session, &manager, surface, call.cold, &input)?;
            call.authorize(&ctx, &input)?;
            Ok(ToolOutput::new(output))
        })
        .await?
    }
}

#[cfg(test)]
#[path = "native/tests.rs"]
mod tests;
