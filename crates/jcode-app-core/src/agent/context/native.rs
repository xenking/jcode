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

#[path = "native/navigation.rs"]
mod navigation;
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
    pub(super) projected: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Surface {
    Sources,
    Stages,
}

impl ContextRuntime {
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
    let sid = session.id();
    !session.owns_native_context_sources()
        || crate::tool::remote_exec::reserved_worker_scope(sid)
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
        if self.tool_lock.is_locked() && self.context_runtime.locked != surface {
            self.invalidate_session_tools();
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
        let bound = BoundCall {
            session: self.session.clone(),
            request: ContextTool {
                surface,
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
            return;
        }
        let allowed = self.context_surface() == Some(Surface::Stages)
            && self.advertised_context_tool(NAME)
            && self.advertised_context_tool(READER)
            && self.session.migration_lease_block().is_none();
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
        let projected = manager.has_native_context_projection();
        if allowed {
            jcode_base::compaction::native_proof::observe_offers(manager, &self.session, cold);
        }
        if changed || self.context_runtime.projected != projected {
            manager.clear_observed_input_tokens();
            self.provider.reset_request_continuation();
            self.provider_session_id = None;
            self.session.forget_provider_session();
            self.cache_tracker.reset();
            self.kv_cache_monitor.reset_for_compaction();
        }
        self.context_runtime.projected = projected;
    }
}

struct BoundCall {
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
