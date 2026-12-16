use super::tool_surface::{LATE_MCP_ANNOUNCEMENT_MARKER, LATE_SKILL_ANNOUNCEMENT_MARKER};
use super::*;
use crate::compaction::{self, CompactionManager, CompactionProjection, ManualSnapcompactPreview};
use crate::prompt::{self, SplitSystemPrompt};
use crate::provider::models::{
    context_limit_for_model_with_provider, provider_for_model_with_hint,
};
use crate::session_telemetry::{self, SessionTelemetry};
use jcode_message_types::ConversationPart;
use jcode_message_types::TokenFamily;
use jcode_session_types::{
    ContextActionForecast, ContextActionMeasurement, ContextActionSavings, ContextActionStatus,
    ContextBreakdown, ContextBreakdownCategory, ContextBreakdownKind as Kind,
    ContextConversationBreakdown, ContextConversationPart, ContextConversationTool, ContextMeter,
    ContextMeterState as State, ContextOccupancySource as Source, ContextOnDemandTools,
};
use std::path::Path;

pub(crate) struct ContextBreakdownSnapshot {
    breakdown: ContextBreakdown,
    compact: Option<ManualSnapcompactPreview>,
}

impl ContextBreakdownSnapshot {
    pub(crate) async fn complete(mut self) -> ContextBreakdown {
        if let Some(compact) = self.compact
            && let Ok(Some((before_tokens, after_tokens))) =
                tokio::task::spawn_blocking(|| compact.measure()).await
            && let Some(forecast) = self.breakdown.action_forecast.as_mut()
        {
            forecast.compact_measurement = Some(ContextActionMeasurement {
                before_tokens,
                after_tokens,
            });
            forecast.compact_status = None;
        }
        self.breakdown
    }
}

impl Agent {
    #[cfg(test)]
    pub(crate) async fn inspect_context_breakdown(
        &self,
        summary_only: bool,
        include_snapcompact: bool,
    ) -> ContextBreakdown {
        self.snapshot_context_breakdown(summary_only, include_snapcompact)
            .await
            .complete()
            .await
    }

    pub(crate) async fn snapshot_context_breakdown(
        &self,
        summary_only: bool,
        include_snapcompact: bool,
    ) -> ContextBreakdownSnapshot {
        let model = self.provider_model();
        let provider = self.provider.name();
        let telemetry = session_telemetry::read_context(self.session.id());
        let mut meter = self.context_policy().await;
        apply_occupancy(&mut meter, &self.session, telemetry.as_ref(), State::Live);
        if summary_only && meter.occupied_tokens.is_some() {
            return ContextBreakdownSnapshot {
                breakdown: meter_only(Some(self.session.id().to_owned()), Some(model), meter),
                compact: None,
            };
        }
        let source = self.session.messages_for_provider_uncached();
        let (action_forecast, compact) = if summary_only {
            (None, None)
        } else {
            let (forecast, compact) = self.forecast_context_actions(&source);
            (Some(forecast), compact)
        };
        let projection = Agent::inspect_messages(
            &self.session,
            source,
            compaction::snapcompact_pages_usable(self.provider.supports_image_input(), &model),
            compaction::CompactionReplayFormat::for_route(provider, &model),
        );
        let tools = self.inspect_tool_definitions(&projection.messages).await;
        let (prompt, skills_chars) = self.system_prompt_with_accounting(None, true);
        let mut counts = Counts {
            family: TokenFamily::from_model(&model),
            openai_wire: compaction::openai_native_replay_route(provider, &model),
            include_snapcompact,
            action_forecast,
            ..Counts::default()
        };
        counts.prompt(&prompt, skills_chars);
        counts.messages(&self.session, &projection, true);
        let hidden_mcp = self.hidden_mcp_definitions(&tools).await;
        counts.tools(&tools, &hidden_mcp, true, &projection.messages, |name| {
            crate::tool::sdk::custom(self.session_id(), name)
        });
        ContextBreakdownSnapshot {
            breakdown: counts.finish(Some(self.session.id().to_owned()), Some(model), meter),
            compact,
        }
    }

    pub(super) async fn record_completed_context_observation(&mut self, prompt_tokens: u64) {
        if prompt_tokens == 0 {
            return;
        }
        self.sync_bound_account_route();
        let policy = self.context_policy().await;
        session_telemetry::save_context(
            &self.session,
            prompt_tokens,
            policy.effective_budget_tokens.map(|n| n as usize),
            self.provider.name(),
            self.provider.active_resolved_credential(),
            self.provider.serving_oauth_account_label(),
            Some(policy),
        );
    }

    async fn context_policy(&self) -> ContextMeter {
        let mut meter = ContextMeter::default();
        let mode = self.registry.compaction().read().await.explicit_mode();
        configure_meter(
            &mut meter,
            Some(self.provider.name()),
            Some(&self.provider_model()),
            self.session.context_cap(),
            self.session.compaction_threshold(),
            Some(self.provider_context_window()),
            mode,
        );
        if let jcode_provider_core::context_pricing::LongContextPricing::Cutoff {
            above_input_tokens,
            ..
        } = self.provider.active_long_context_pricing()
        {
            meter.long_context_pricing_above_input_tokens = Some(above_input_tokens);
        }
        let jcode_compaction = self.provider.uses_jcode_compaction();
        if !jcode_compaction {
            meter.compaction_threshold_tokens = self
                .provider
                .native_compaction_threshold_tokens()
                .map(|n| n as u64);
            meter.compaction_mode = meter
                .compaction_threshold_tokens
                .map(|_| "provider_native".into());
        }
        if self.is_swarm_worker() && jcode_compaction {
            meter.compaction_threshold_tokens = None;
            meter.compaction_mode = Some("worker".into());
        }
        if !jcode_compaction || self.is_swarm_worker() {
            meter.idle_precompaction_tokens = None;
        }
        meter
    }
}

impl Agent {
    fn forecast_context_actions(
        &self,
        messages: &[Message],
    ) -> (ContextActionForecast, Option<ManualSnapcompactPreview>) {
        let compaction = self.registry.compaction();
        let Ok(manager) = compaction.try_read() else {
            return (
                ContextActionForecast::unavailable(ContextActionStatus::Busy),
                None,
            );
        };
        if manager.is_compacting() {
            return (
                ContextActionForecast::unavailable(ContextActionStatus::Busy),
                None,
            );
        }
        let (compact_status, compact) =
            if self.is_swarm_worker() || !self.provider.supports_compaction() {
                (ContextActionStatus::Unsupported, None)
            } else {
                match manager.snapshot_manual_snapcompact(messages, &*self.provider) {
                    Ok(compact) => (ContextActionStatus::SavingsUnknown, compact),
                    Err(_) => (ContextActionStatus::NoEligible, None),
                }
            };
        let start = manager.active_start(messages);
        let config = manager.manual_tool_shake_config();
        let (shake, shake_status) = match self.session.preview_shake_stored_messages(start, &config)
        {
            compaction::ShakeOutcome::Shaken { tokens_saved, .. } => (
                Some(ContextActionSavings::Estimate {
                    tokens: tokens_saved as u64,
                }),
                None,
            ),
            compaction::ShakeOutcome::NoChange => (None, Some(ContextActionStatus::NoEligible)),
        };
        (
            ContextActionForecast {
                current_tokens: None,
                compact: None,
                shake,
                compact_measurement: None,
                compact_status: Some(compact_status),
                shake_status,
            },
            compact,
        )
    }
}

/// No Agent or provider route is constructed to inspect an unloaded session.
pub(crate) fn inspect_saved(
    session: &Session,
    summary_only: bool,
    include_snapcompact: bool,
) -> ContextBreakdown {
    let model = session.model();
    let telemetry = session_telemetry::read_context(session.id());
    let matching = telemetry
        .as_ref()
        .filter(|sample| sample.matches_session(session));
    let provider = matching
        .and_then(|sample| sample.serving_provider.as_deref())
        .or_else(|| {
            model.and_then(|model| provider_for_model_with_hint(model, session.provider_key()))
        })
        .or(session.provider_key());
    let cap = session.context_cap().filter(|n| *n > 0).map(|n| n as u64);
    let historical_policy = matching.and_then(|sample| sample.context_policy.as_ref());
    let mut meter = historical_policy
        .filter(|policy| policy.session_cap_tokens == cap)
        .cloned()
        .unwrap_or_else(|| ContextMeter {
            session_cap_tokens: cap,
            model_window_tokens: model
                .and_then(|model| context_limit_for_model_with_provider(model, provider))
                .map(|n| n as u64),
            effective_budget_tokens: matching
                .filter(|_| historical_policy.is_none())
                .and_then(|sample| sample.context_limit)
                .map(|n| n as u64),
            ..Default::default()
        });
    apply_occupancy(&mut meter, session, telemetry.as_ref(), State::Saved);
    if summary_only && meter.occupied_tokens.is_some() {
        return meter_only(
            Some(session.id().to_owned()),
            session.model().map(str::to_owned),
            meter,
        );
    }
    let past_request = meter.occupied_tokens.is_some()
        || session.last_provider_request_at().is_some()
        || session
            .iter_messages()
            .any(|message| message.role == Role::Assistant);
    let mut counts = Counts {
        family: session
            .model()
            .map_or_else(TokenFamily::default, TokenFamily::from_model),
        openai_wire: provider.zip(model).is_some_and(|(provider, model)| {
            compaction::openai_native_replay_route(provider, model)
        }),
        include_snapcompact,
        ..Counts::default()
    };
    let recorded = crate::session::load_prompt_inputs(session.id())
        .filter(|inputs| inputs.working_dir == session.working_dir().map(str::to_owned));
    if let Some((inputs, snapshot)) = recorded
        .as_ref()
        .and_then(|inputs| Some((inputs, inputs.static_prompt.as_ref()?)))
    {
        let prompt = SplitSystemPrompt {
            static_part: snapshot.text.clone(),
            dynamic_part: String::new(),
        };
        counts.prompt(&prompt, snapshot.skills_chars(&inputs.skills));
    } else if !past_request {
        let (prompt, skills_chars) = bootstrap_prompt(
            session.working_dir().map(Path::new),
            session.is_canary(),
            session.system_prompt(),
        );
        counts.prompt(&prompt, Some(skills_chars));
    }
    let format = provider.zip(model).map_or_else(
        compaction::CompactionReplayFormat::default,
        |(provider, model)| compaction::CompactionReplayFormat::for_route(provider, model),
    );
    // Saved sessions do not carry the provider's image capability. Only a
    // model policy that explicitly rules pages out makes this projection known.
    let snapcompact_known =
        model.is_some_and(|model| !compaction::snapcompact_pages_usable(true, model));
    let projection = Agent::inspect_messages(
        session,
        session.messages_for_provider_uncached(),
        false,
        format,
    );
    counts.messages(session, &projection, snapcompact_known);
    if let Some(tools) = super::tool_replay::saved_context_tools(session) {
        counts.tools(&tools, &[], false, &projection.messages, |_| false);
    } else if counts.openai_wire {
        counts.tools(&[], &[], false, &projection.messages, |_| false);
        counts.unattributed_tokens += counts.dynamic_tokens.take().unwrap_or_default()
            + counts.builtin_tokens.take().unwrap_or_default()
            + counts.agent_tokens.take().unwrap_or_default();
    }
    counts.finish(
        Some(session.id().to_owned()),
        session.model().map(str::to_owned),
        meter,
    )
}

pub(crate) async fn inspect_draft(
    provider_template: &Arc<dyn Provider>,
    model: Option<&str>,
    cwd: Option<&Path>,
    include_snapcompact: bool,
) -> ContextBreakdown {
    let default_model = provider_template.model();
    let model = model.unwrap_or(&default_model);
    let selected_template = model == default_model;
    let provider = if selected_template {
        Some(provider_template.name())
    } else {
        provider_for_model_with_hint(model, None)
    };
    let window = if selected_template {
        Some(provider_template.context_window())
    } else {
        context_limit_for_model_with_provider(model, provider)
    };
    let (prompt, skills_chars) = bootstrap_prompt(cwd, false, None);
    let registry = Registry::new(provider_template.clone()).await;
    let selection = crate::config::config().tools.selection();
    let mut tools = registry.definitions(selection.allowed_tools.as_ref()).await;
    tools.retain(|tool| !registry.tool_is_disabled(&selection.disabled_tools, &tool.name));
    Agent::apply_selfdev_tool_surface(
        &mut tools,
        false,
        cwd.and_then(jcode_selfdev_types::desktop_repo_root)
            .is_some(),
    );
    if selected_template {
        let loader = crate::tool::load_tools::LOAD_TOOLS_NAME;
        let loader_allowed = selection
            .allowed_tools
            .as_ref()
            .is_none_or(|set| registry.tool_is_allowed(set, loader))
            && !registry.tool_is_disabled(&selection.disabled_tools, loader);
        let native = crate::config::config().tools.mcp_tools != crate::config::McpToolsMode::Eager
            && provider_template.supports_deferred_tools();
        crate::tool::load_tools::apply_deferral(&mut tools, native, loader_allowed, |_| false);
    }
    let mut counts = Counts {
        family: TokenFamily::from_model(model),
        openai_wire: provider
            .is_some_and(|provider| compaction::openai_native_replay_route(provider, model)),
        conversation_tokens: Some(0),
        snapcompact_tokens: Some(0),
        include_snapcompact,
        ..Counts::default()
    };
    counts.prompt(&prompt, Some(skills_chars));
    counts.tools(&tools, &[], false, &[], |_| false);
    // The draft has a local baseline, not a discovered per-session tool surface.
    counts.forget_dynamic_tools();
    let mut meter = ContextMeter {
        state: State::Draft,
        ..Default::default()
    };
    configure_meter(&mut meter, provider, Some(model), None, None, window, None);
    counts.finish(None, Some(model.to_owned()), meter)
}

pub(crate) fn unavailable(session_id: String) -> ContextBreakdown {
    Counts::default().finish(Some(session_id), None, ContextMeter::default())
}

fn meter_only(
    session_id: Option<String>,
    model: Option<String>,
    meter: ContextMeter,
) -> ContextBreakdown {
    ContextBreakdown {
        session_id,
        model,
        total_tokens: meter.occupied_tokens,
        limit_tokens: meter.effective_budget_tokens,
        estimated: true,
        categories: Vec::new(),
        meter: Some(meter),
        residual_tokens: None,
        on_demand_tools: None,
        action_forecast: None,
        conversation: None,
    }
}

fn bootstrap_prompt(
    cwd: Option<&Path>,
    canary: bool,
    custom: Option<&str>,
) -> (SplitSystemPrompt, usize) {
    if let Some(custom) = custom {
        return (
            SplitSystemPrompt {
                static_part: custom.to_owned(),
                dynamic_part: String::new(),
            },
            0,
        );
    }
    let global = SkillRegistry::shared_snapshot();
    let registry = SkillRegistry::effective_for_working_dir(&global, cwd);
    let skills = Agent::prompt_skill_infos(&registry);
    let (prompt, info) = prompt::build_system_prompt_split(None, &skills, canary, None, cwd);
    (prompt, info.skills_chars)
}

fn configure_meter(
    meter: &mut ContextMeter,
    provider: Option<&str>,
    model: Option<&str>,
    cap: Option<usize>,
    threshold_override: Option<usize>,
    window: Option<usize>,
    mode: Option<crate::config::CompactionMode>,
) {
    meter.session_cap_tokens = cap.filter(|cap| *cap > 0).map(|cap| cap as u64);
    let Some(window) = window.filter(|window| *window > 0) else {
        return;
    };
    let mut compaction = CompactionManager::new().with_budget(window);
    compaction.set_active_model(provider, model);
    compaction.set_context_cap_override(cap);
    compaction.set_compaction_threshold_override(threshold_override);
    if let Some(mode) = mode {
        compaction.set_mode(mode);
    }
    meter.model_window_tokens = Some(window as u64);
    meter.effective_budget_tokens = Some(compaction.token_budget() as u64);
    meter.compaction_mode = Some(compaction.mode().as_str().into());
    meter.compaction_threshold_tokens = compaction
        .reactive_compaction_threshold_tokens()
        .map(|n| n as u64);
    meter.idle_precompaction_tokens = compaction.idle_precompaction_tokens().map(|n| n as u64);
}

fn apply_occupancy(
    meter: &mut ContextMeter,
    session: &Session,
    telemetry: Option<&SessionTelemetry>,
    state: State,
) {
    meter.state = state;
    meter.occupied_tokens = None;
    meter.source = Source::Unknown;
    meter.measured_at_ms = None;
    meter.route = None;
    let report = if let Some(telemetry) = telemetry {
        (telemetry.context_tokens > 0 && telemetry.matches_session(session)).then(|| {
            meter.route = telemetry
                .route_api_method
                .clone()
                .or_else(|| telemetry.serving_provider.clone());
            (
                Some(telemetry.measured_at),
                telemetry.context_tokens,
                Source::ProviderReported,
            )
        })
    } else {
        session.iter_messages().rev().find_map(|message| {
            let tokens = message.token_usage.as_ref()?.prompt_tokens?;
            (tokens > 0).then_some((message.timestamp, tokens, Source::HistoricalReport))
        })
    };
    let compacted = session
        .replay_events()
        .iter()
        .rev()
        .find_map(|event| match &event.kind {
            crate::session::StoredReplayEventKind::Compaction { post_tokens, .. } => {
                Some((event.timestamp, *post_tokens))
            }
            _ => None,
        });
    if let Some((when, post_tokens)) = compacted.filter(|(when, _)| {
        !report.is_some_and(|(reported_at, _, _)| {
            reported_at.is_some_and(|reported_at| reported_at > *when)
        })
    }) {
        meter.occupied_tokens = post_tokens;
        if post_tokens.is_some() {
            meter.source = Source::CompactionEstimate;
            meter.measured_at_ms = Some(when.timestamp_millis());
        }
        meter.route = None;
    } else if let Some((when, tokens, source)) = report {
        meter.occupied_tokens = Some(tokens);
        meter.source = source;
        meter.measured_at_ms = when.map(|when| when.timestamp_millis());
    }
}

#[derive(Default)]
struct Counts {
    family: TokenFamily,
    openai_wire: bool,
    include_snapcompact: bool,
    prompt_present: bool,
    system_tokens: Option<usize>,
    skill_tokens: Option<usize>,
    builtin_tokens: Option<usize>,
    dynamic_tokens: Option<usize>,
    on_demand: Option<ContextOnDemandTools>,
    agent_tokens: Option<usize>,
    conversation_tokens: Option<usize>,
    conversation_parts: [usize; ConversationPart::ALL.len()],
    conversation_tools: HashMap<String, usize>,
    snapcompact_tokens: Option<usize>,
    dynamic_reminder_tokens: usize,
    unattributed_tokens: usize,
    action_forecast: Option<ContextActionForecast>,
}

#[cfg(test)]
mod wire_accounting_tests {
    use super::*;

    fn fixture() -> (Vec<Message>, ToolDefinition) {
        let tool = ToolDefinition::new(
            "mcp__fixture__lookup",
            "x".repeat(400),
            serde_json::json!({"type":"object","properties":{}}),
        )
        .deferred();
        let call = Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "call_1".into(),
                name: "mcp".into(),
                input: serde_json::json!({}),
                thought_signature: None,
            }]
            .into(),
            timestamp: None,
            tool_duration_ms: None,
        };
        let mut result = Message::tool_result("call_1", "found", false);
        let mut blocks = result.content.to_vec();
        blocks.push(ContentBlock::ToolReference {
            tool_use_id: "call_1".into(),
            tool_name: tool.name.clone(),
        });
        crate::provider::openai_request::freeze_deferred_tools(
            &mut blocks,
            std::slice::from_ref(&tool),
        );
        result.content = blocks.into();
        (vec![call, result], tool)
    }

    #[test]
    fn frozen_wire_schema_is_counted_once_with_or_without_catalog() {
        let (messages, original) = fixture();
        let mut updated = original.clone();
        updated.description = "new and different".into();
        let mut input = crate::provider::openai_request::build_responses_input(&messages);
        crate::provider::openai_request::insert_additional_tools(
            &mut input,
            &messages,
            &[updated.clone()],
        );
        let definitions = input
            .iter()
            .find(|item| item["type"] == "additional_tools")
            .unwrap()["tools"]
            .as_array()
            .unwrap();
        assert_eq!(definitions.len(), 1);
        assert_eq!(definitions[0]["description"], original.description);
        let expected = TokenFamily::OpenAi.tokens_for_bytes(definitions[0].to_string().len());
        for catalog in [vec![updated], vec![]] {
            let mut counts = Counts {
                family: TokenFamily::OpenAi,
                openai_wire: true,
                ..Counts::default()
            };
            counts.tools(&catalog, &[], true, &messages, |_| false);
            assert_eq!(counts.dynamic_tokens, Some(expected));
        }
    }

    #[test]
    fn snapshot_is_not_counted_as_conversation() {
        let (messages, tool) = fixture();
        let mut without_snapshot = messages.clone();
        let mut blocks = without_snapshot[1].content.to_vec();
        blocks.retain(|block| !matches!(block, ContentBlock::ProviderNative { .. }));
        without_snapshot[1].content = blocks.into();
        let session = Session::create(None, None);
        let measure = |messages| {
            let projection = CompactionProjection {
                messages,
                snapcompact_message_index: None,
            };
            let mut counts = Counts {
                family: TokenFamily::OpenAi,
                openai_wire: true,
                ..Counts::default()
            };
            counts.messages(&session, &projection, true);
            counts.tools(
                std::slice::from_ref(&tool),
                &[],
                true,
                &projection.messages,
                |_| false,
            );
            (counts.conversation_tokens, counts.dynamic_tokens)
        };
        assert_eq!(measure(messages), measure(without_snapshot));
    }

    #[test]
    fn only_serialized_references_are_charged() {
        let (messages, tool) = fixture();
        let estimate = |messages: &[Message]| {
            let mut counts = Counts {
                family: TokenFamily::OpenAi,
                openai_wire: true,
                ..Counts::default()
            };
            counts.tools(std::slice::from_ref(&tool), &[], true, messages, |_| false);
            counts.dynamic_tokens.unwrap()
        };
        let expected = estimate(&messages);
        assert!(expected > 0);
        let mut duplicates = messages.clone();
        duplicates.extend(messages.clone());
        assert_eq!(estimate(&duplicates), expected);
        let mut orphan = messages.clone();
        orphan.remove(0);
        let mut blocks = orphan[0].content.to_vec();
        blocks.retain(|block| !matches!(block, ContentBlock::ToolResult { .. }));
        orphan[0].content = blocks.into();
        assert_eq!(estimate(&orphan), 0);
    }
}

fn openai_replay_metadata(block: &ContentBlock) -> bool {
    matches!(block, ContentBlock::ToolReference { .. })
        || matches!(block, ContentBlock::ProviderNative { provider, item }
            if provider == "openai" && item.get("type").and_then(|v| v.as_str()) == Some("jcode_deferred_tools"))
}

impl Counts {
    fn forget_dynamic_tools(&mut self) {
        self.dynamic_tokens = None;
        self.on_demand = None;
    }

    fn prompt(&mut self, prompt: &SplitSystemPrompt, skills_chars: Option<usize>) {
        self.prompt_present = true;
        // Only the section sizes are known here, not their text.
        let tokens = self.family.tokens_for_bytes(prompt.chars());
        if let Some(skills) = skills_chars.filter(|&skills| skills <= prompt.static_part.len()) {
            let skills = self.family.tokens_for_bytes(skills);
            self.system_tokens = Some(tokens.saturating_sub(skills));
            self.skill_tokens = Some(skills);
        } else {
            self.unattributed_tokens += tokens;
        }
    }

    fn messages(
        &mut self,
        session: &Session,
        projection: &CompactionProjection,
        snapcompact_known: bool,
    ) {
        // Every system-display message is harness-injected context, not a user
        // turn. Skill and MCP announcements keep their own categories; the rest
        // is reported as conversation reminders.
        let mut injected = HashSet::new();
        let mut swarm_notice_times = HashSet::new();
        let mut special = HashMap::new();
        for message in session.iter_messages() {
            if super::await_notices::stored_swarm_notice(message).is_some() {
                swarm_notice_times.insert(message.timestamp);
            }
            if message.display_role != Some(StoredDisplayRole::System) {
                continue;
            }
            let [ContentBlock::Text { text, .. }] = message.content.as_ref() else {
                continue;
            };
            let key = (message.timestamp, text.as_str());
            injected.insert(key);
            if let Some(kind) = reminder_kind(text) {
                special.insert(key, kind);
            }
        }
        // Tool results carry only the call id. Resolve it to the tool name once
        // so the breakdown can show the top tools by tokens.
        let mut tool_names: HashMap<&str, &str> = HashMap::new();
        for message in &projection.messages {
            for block in message.content.iter() {
                match block {
                    ContentBlock::ToolUse { id, name, .. } => {
                        tool_names.insert(id.as_str(), name.as_str());
                    }
                    ContentBlock::ToolReference {
                        tool_use_id,
                        tool_name,
                    } => {
                        tool_names.entry(tool_use_id.as_str()).or_insert(tool_name);
                    }
                    _ => {}
                }
            }
        }
        let mut tokens = 0;
        self.snapcompact_tokens = projection.snapcompact_message_index.is_none().then_some(0);
        for (index, message) in projection.messages.iter().enumerate() {
            if self.include_snapcompact && projection.snapcompact_message_index == Some(index) {
                self.snapcompact_tokens = snapcompact_known
                    .then(|| compaction::message_token_estimate(self.family, message));
                continue;
            }
            // OpenAI consumes references and snapshots as replay metadata. The
            // resulting additional_tools item is accounted for in tools().
            let mut filtered = None;
            if self.openai_wire
                && message.role == Role::User
                && message.content.iter().any(openai_replay_metadata)
            {
                let content: Vec<_> = message
                    .content
                    .iter()
                    .filter(|block| !openai_replay_metadata(block))
                    .cloned()
                    .collect();
                let mut copy = message.clone();
                copy.content = content.into();
                filtered = Some(copy);
            }
            let message = filtered.as_ref().unwrap_or(message);
            let size = compaction::message_token_estimate(self.family, message);
            // A reminder is one injected text block whose exact timestamp and
            // text are on the session record.
            let reminder = match (&message.role, message.content.as_ref()) {
                (Role::User, [ContentBlock::Text { text, .. }])
                    if injected.contains(&(message.timestamp, text.as_str()))
                        || (swarm_notice_times.contains(&message.timestamp)
                            && super::await_notices::is_swarm_notice(text)) =>
                {
                    Some(text.as_str())
                }
                _ => None,
            };
            match reminder.and_then(|text| special.get(&(message.timestamp, text)).copied()) {
                Some(Reminder::Skill) => {
                    if let Some(skills) = &mut self.skill_tokens {
                        *skills += size;
                    } else {
                        self.unattributed_tokens += size;
                    }
                }
                Some(Reminder::Mcp) => self.dynamic_reminder_tokens += size,
                None => {
                    let is_reminder = reminder.is_some();
                    let before = tokens;
                    let mut largest = None;
                    for block in message.content.iter() {
                        let (part, cost) = compaction::conversation_block_tokens(
                            self.family,
                            message.role.clone(),
                            block,
                            is_reminder,
                        );
                        self.conversation_parts[part.index()] += cost;
                        largest = match largest {
                            Some((index, best)) if best >= cost => Some((index, best)),
                            _ => Some((part.index(), cost)),
                        };
                        if let ContentBlock::ToolResult { tool_use_id, .. } = block {
                            let name = tool_names
                                .get(tool_use_id.as_str())
                                .copied()
                                .unwrap_or("unknown");
                            *self.conversation_tools.entry(name.to_owned()).or_default() += cost;
                        }
                        tokens += cost;
                    }
                    // Per-block rounding can differ from the one-message
                    // estimate by a token or two. Keep the Conversation total
                    // byte-identical to the previous accounting by putting the
                    // difference on the largest part.
                    if let Some((index, _)) = largest {
                        let part_sum = tokens - before;
                        let mut delta = size as i64 - part_sum as i64;
                        if delta != 0 {
                            let mut order: Vec<_> = (0..ConversationPart::ALL.len())
                                .filter(|index| self.conversation_parts[*index] > 0)
                                .collect();
                            order.sort_by_key(|index| {
                                std::cmp::Reverse(self.conversation_parts[*index])
                            });
                            order.retain(|slot| *slot != index);
                            order.insert(0, index);
                            for slot in order {
                                let next = self.conversation_parts[slot] as i64 + delta;
                                if next >= 0 {
                                    self.conversation_parts[slot] = next as usize;
                                    break;
                                }
                                self.conversation_parts[slot] = 0;
                                delta = next;
                            }
                        }
                        tokens = before + size;
                    }
                }
            }
        }
        self.conversation_tokens = Some(tokens);
    }

    /// `complete` says `tools` plus `hidden_mcp` is every definition the
    /// session can reach. A saved sidecar is not: it cannot show tools the
    /// fixed `mcp` surface kept out of the list.
    fn tools(
        &mut self,
        tools: &[ToolDefinition],
        hidden_mcp: &[ToolDefinition],
        complete: bool,
        messages: &[Message],
        custom: impl Fn(&str) -> bool,
    ) {
        let references: HashSet<_> = messages
            .iter()
            .flat_map(|message| message.content.iter())
            .filter_map(|block| match block {
                ContentBlock::ToolReference { tool_name, .. } => Some(tool_name.as_str()),
                _ => None,
            })
            .collect();
        let mut wire_input = if self.openai_wire && !references.is_empty() {
            crate::provider::openai_request::build_responses_input(messages)
        } else {
            Vec::new()
        };
        if self.openai_wire && !references.is_empty() {
            crate::provider::openai_request::insert_additional_tools(
                &mut wire_input,
                messages,
                tools,
            );
        }
        let wire_tools: Vec<_> = wire_input
            .iter()
            .filter(|item| item.get("type").and_then(|v| v.as_str()) == Some("additional_tools"))
            .filter_map(|item| item.get("tools").and_then(|v| v.as_array()))
            .flatten()
            .collect();
        let wire_names: HashSet<_> = wire_tools
            .iter()
            .filter_map(|tool| tool.get("name").and_then(|v| v.as_str()))
            .collect();
        let (mut builtin, mut dynamic, mut agents) = (0, 0, 0);
        let mut on_demand = ContextOnDemandTools::default();
        // A deferred definition costs nothing until a transcript reference
        // loads it, which is exactly when the provider wire starts carrying it.
        let (sent, waiting): (Vec<_>, Vec<_>) = tools.iter().partition(|tool| {
            !tool.defer_loading || (!self.openai_wire && references.contains(tool.name.as_str()))
        });
        for tool in waiting.into_iter().chain(hidden_mcp) {
            if self.openai_wire && wire_names.contains(tool.name.as_str()) {
                continue;
            }
            if tool.name.starts_with("mcp__") {
                on_demand.mcp_tools += 1;
            } else {
                on_demand.other_tools += 1;
            }
            on_demand.estimated_tokens += tool.prompt_token_estimate(self.family) as u64;
        }
        let total = on_demand.mcp_tools + on_demand.other_tools;
        self.on_demand = (complete || total > 0).then_some(on_demand);
        for tool in sent {
            let tokens = tool.prompt_token_estimate(self.family);
            if tool.name.starts_with("mcp__") || custom(&tool.name) {
                dynamic += tokens;
            } else {
                let instructions = crate::tool::swarm_instruction_tokens(tool, self.family);
                agents += instructions;
                builtin += tokens - instructions;
            }
        }
        for tool in wire_tools {
            let tokens = self.family.tokens_for_bytes(tool.to_string().len());
            let name = tool
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            if name.starts_with("mcp__") || custom(name) {
                dynamic += tokens;
            } else {
                builtin += tokens;
            }
        }
        self.builtin_tokens = Some(builtin);
        self.dynamic_tokens = Some(dynamic);
        self.agent_tokens = Some(agents);
    }

    fn finish(
        self,
        session_id: Option<String>,
        model: Option<String>,
        mut meter: ContextMeter,
    ) -> ContextBreakdown {
        let counts = [
            (
                Kind::SystemPrompt,
                self.system_tokens.map(|tokens| tokens as u64),
            ),
            (
                Kind::BuiltinTools,
                self.builtin_tokens.map(|tokens| tokens as u64),
            ),
            (
                Kind::SkillsModes,
                self.skill_tokens.map(|tokens| tokens as u64),
            ),
            (
                Kind::DynamicTools,
                self.dynamic_tokens
                    .map(|tokens| (tokens + self.dynamic_reminder_tokens) as u64),
            ),
            (Kind::Agents, self.agent_tokens.map(|tokens| tokens as u64)),
            (
                Kind::Conversation,
                self.conversation_tokens.map(|tokens| tokens as u64),
            ),
        ];
        let not_attributed = (self.unattributed_tokens
            + if self.dynamic_tokens.is_none() {
                self.dynamic_reminder_tokens
            } else {
                0
            }) as u64;
        let categories: Vec<_> = counts
            .into_iter()
            .chain(self.include_snapcompact.then_some((
                Kind::Snapcompact,
                self.snapcompact_tokens.map(|tokens| tokens as u64),
            )))
            .chain([(
                Kind::Unattributed,
                (not_attributed > 0).then_some(not_attributed),
            )])
            .map(|(kind, tokens)| ContextBreakdownCategory { kind, tokens })
            .collect();
        let estimated_total = categories
            .iter()
            .filter_map(|category| category.tokens)
            .sum::<u64>();
        let local_total = (self.prompt_present
            && self.conversation_tokens.is_some()
            && (!self.include_snapcompact || self.snapcompact_tokens.is_some())
            && self.builtin_tokens.is_some())
        .then_some(estimated_total);
        if meter.occupied_tokens.is_none()
            && let Some(local_total) = local_total
        {
            meter.occupied_tokens = Some(local_total);
            meter.source = Source::LocalEstimate;
        }
        let residual_tokens = (categories.iter().any(|category| category.tokens.is_some())
            && matches!(
                meter.source,
                Source::ProviderReported | Source::HistoricalReport | Source::CompactionEstimate
            ))
        .then(|| {
            i64::try_from(
                i128::from(meter.occupied_tokens.unwrap_or_default()) - i128::from(estimated_total),
            )
            .ok()
        })
        .flatten();
        let conversation = self.conversation_tokens.map(|total| {
            let mut parts: Vec<_> = ConversationPart::ALL
                .into_iter()
                .zip(self.conversation_parts)
                .filter_map(|(kind, tokens)| {
                    (tokens > 0).then_some(ContextConversationPart {
                        kind,
                        tokens: tokens as u64,
                        tools: Vec::new(),
                    })
                })
                .collect();
            // The tool-results row carries the top tools by tokens. Names only:
            // never arguments, paths or result content.
            let mut tools: Vec<_> = self
                .conversation_tools
                .into_iter()
                .map(|(name, tokens)| ContextConversationTool {
                    name,
                    tokens: tokens as u64,
                })
                .collect();
            tools.sort_by(|a, b| b.tokens.cmp(&a.tokens).then_with(|| a.name.cmp(&b.name)));
            tools.truncate(8);
            if let Some(row) = parts
                .iter_mut()
                .find(|part| part.kind == ConversationPart::ToolResults)
                && !tools.is_empty()
            {
                row.tools = tools;
            }
            ContextConversationBreakdown {
                total_tokens: Some(total as u64),
                parts,
            }
        });
        ContextBreakdown {
            session_id,
            model,
            total_tokens: meter.occupied_tokens,
            limit_tokens: meter.effective_budget_tokens,
            estimated: true,
            categories,
            action_forecast: self.action_forecast.map(|mut forecast| {
                forecast.current_tokens = local_total;
                forecast
            }),
            meter: Some(meter),
            residual_tokens,
            on_demand_tools: self.on_demand,
            conversation,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Reminder {
    Skill,
    Mcp,
}

fn reminder_kind(text: &str) -> Option<Reminder> {
    let body = text.strip_prefix("<system-reminder>\n")?;
    if body.starts_with("# Active Skill\n")
        || body.starts_with(LATE_SKILL_ANNOUNCEMENT_MARKER)
        || body.starts_with(crate::skill::MODE_OFF_REMINDER)
    {
        Some(Reminder::Skill)
    } else if body.starts_with(LATE_MCP_ANNOUNCEMENT_MARKER) {
        Some(Reminder::Mcp)
    } else {
        None
    }
}

impl Agent {
    /// MCP definitions the registry holds but the provider-visible list omits,
    /// because the fixed `mcp` search surface stands in for them. Native
    /// deferred loading keeps them in the list, so this is empty there.
    async fn hidden_mcp_definitions(&self, listed: &[ToolDefinition]) -> Vec<ToolDefinition> {
        let mut hidden = self.build_filtered_tool_definitions_raw().await;
        let listed: HashSet<_> = listed.iter().map(|tool| tool.name.as_str()).collect();
        hidden
            .retain(|tool| tool.name.starts_with("mcp__") && !listed.contains(tool.name.as_str()));
        hidden
    }

    pub(super) async fn inspect_tool_definitions(
        &self,
        messages: &[Message],
    ) -> Vec<ToolDefinition> {
        let native = self.native_deferred_mcp();
        let locked = self.tool_lock.locked_for(native);
        if !native
            && let Some(locked) = locked
            && (!self.tool_lock.mcp_eager()
                || self.tool_lock.late_register_resolved()
                || !self.registry_has_new_mcp_tools(locked).await)
        {
            return locked.to_vec();
        }
        let mut tools = self.build_filtered_tool_definitions().await;
        if native && let Some(locked) = locked {
            let names: HashSet<_> = locked.iter().map(|tool| tool.name.as_str()).collect();
            tools.retain(|tool| tool.defer_loading && !names.contains(tool.name.as_str()));
            tools.splice(..0, locked.iter().cloned());
        }
        self.inspect_revealed_tools(tools, messages)
    }
}

impl Agent {
    fn inspect_messages(
        session: &Session,
        messages: Vec<Message>,
        archive: bool,
        format: compaction::CompactionReplayFormat,
    ) -> CompactionProjection {
        let mut projection = if let Some(state) = session.compaction().as_deref() {
            let mut manager = CompactionManager::new();
            manager.restore_persisted_state(state, messages.len());
            manager.inspect_provider_messages(session, &messages, archive, format)
        } else {
            CompactionProjection {
                messages,
                snapcompact_message_index: None,
            }
        };
        Self::shape_context_reminders(session, &mut projection.messages);
        projection.messages = Self::bounded_outbound_images(projection.messages);
        projection
    }
}
