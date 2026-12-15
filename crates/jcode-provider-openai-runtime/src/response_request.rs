use super::*;
use jcode_message_types::PersistentTurnState;

impl OpenAIProvider {
    /// The API effort the user configuration selects for `model`, before the
    /// cache-preserving timeline may hold it at an older baseline.
    pub(super) fn desired_api_reasoning_effort(&self, model: &str) -> Option<String> {
        let reasoning_effort = self.effective_effort_for_model(model);
        // Map the `swarm` sentinel (and any future aliases) to the real effort
        // value the API understands.
        self.api_reasoning_effort(reasoning_effort.as_deref())
    }

    /// Plan the cache-preserving effort update for the next request without
    /// committing it. Cache telemetry uses this before the request reaches the
    /// wire.
    pub(super) fn peek_responses_effort(
        &self,
        messages: &[jcode_message_types::Message],
        model: &str,
        chatgpt: bool,
        compaction_blocked: bool,
    ) -> responses_effort::WireEffortPlan {
        let desired = self.desired_api_reasoning_effort(model);
        self.responses_effort_timeline
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .peek(responses_effort::EffortPlanContext {
                messages,
                model,
                chatgpt,
                compaction_blocked,
                desired: desired.as_deref(),
            })
    }

    /// Commit the effort plan for the request being built and rewrite it onto
    /// the request body.
    pub(super) fn apply_responses_effort(
        &self,
        messages: &[jcode_message_types::Message],
        request: &mut Value,
        chatgpt: bool,
    ) -> responses_effort::WireEffortPlan {
        let model = openai_request_model(request);
        let desired = request
            .get("reasoning")
            .and_then(|reasoning| reasoning.get("effort"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let persistent = persistent_reasoning::enabled(request);
        let compaction_blocked = persistent
            || request.get("context_management").is_some()
            || request
                .get("input")
                .and_then(Value::as_array)
                .is_some_and(|input| {
                    input
                        .iter()
                        .any(|item| item.get("type").and_then(Value::as_str) == Some("compaction"))
                });
        let plan = self
            .responses_effort_timeline
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .plan(responses_effort::EffortPlanContext {
                messages,
                model: &model,
                chatgpt,
                compaction_blocked,
                desired: desired.as_deref(),
            });
        if !persistent {
            responses_effort::apply_to_request(request, messages, &plan);
        }
        plan
    }

    // Only Persistent can use a client budget. Codex sends disabled and a
    // compacted API switch sends max. Explicit Max must not get a deadline.
    pub(super) fn apply_client_budget(
        request: &mut Value,
        messages: &[ChatMessage],
        requested: Option<&str>,
    ) -> Option<PersistentTurnState> {
        if requested != Some("persistent")
            || messages.is_empty()
            || !matches!(
                request["reasoning"]["effort"].as_str(),
                Some("disabled" | "max")
            )
        {
            return None;
        }
        // A tool result is a user-role message, not a new turn.
        let start = messages
            .iter()
            .rev()
            .find(|m| {
                m.role == jcode_message_types::Role::User
                    && !m
                        .content
                        .iter()
                        .any(|b| matches!(b, jcode_message_types::ContentBlock::ToolResult { .. }))
            })
            .and_then(|m| m.timestamp)
            .unwrap_or_else(chrono::Utc::now);
        let deadline = start + chrono::Duration::hours(persistent_reasoning::BUDGET_HOURS);
        let mode = if request["reasoning"]["effort"] == "max" {
            PersistentTurnState::FellBackToMax
        } else {
            PersistentTurnState::Persistent {
                started_at: start,
                deadline,
            }
        };
        let input = request.get_mut("input").and_then(Value::as_array_mut)?;
        let pos = input
            .iter()
            .rposition(|item| item["role"] == "user")
            .unwrap_or(0);
        input.insert(pos, serde_json::json!({"role":"developer", "content":format!(
            "<persistent_mode>\nKeep working on the requested task until complete. Verify the result and follow through on useful in-scope next steps. Respect user boundaries. The task deadline is {}. Use the clock if available to check time. Finish promptly once done, without waiting out the budget.\n</persistent_mode>", deadline.to_rfc3339()
        )}));
        Some(mode)
    }

    /// Shared request settings keep speculative warmup and foreground generation
    /// identical even when reasoning, tools, cache policy, or service tier change.
    pub(super) async fn response_request(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolDefinition],
        system: &str,
    ) -> Result<(Value, Option<String>, Option<PersistentTurnState>)> {
        let model_id = self.model_id().await;
        let credentials = self.credentials.read().await;
        let (tier, route) = self.request_speed_tier(&model_id, &credentials)?;
        let (request, persistent) = self.response_request_with_tier(
            &model_id,
            messages,
            tools,
            system,
            Self::is_chatgpt_mode(&credentials),
            tier.as_deref(),
        );
        Ok((request, route, persistent))
    }

    #[cfg(test)]
    pub(super) fn response_request_for_model(
        &self,
        model_id: &str,
        messages: &[ChatMessage],
        tools: &[ToolDefinition],
        system: &str,
        is_chatgpt_mode: bool,
    ) -> Value {
        let tier = self.effective_service_tier(model_id);
        self.response_request_with_tier(
            model_id,
            messages,
            tools,
            system,
            is_chatgpt_mode,
            tier.as_deref(),
        )
        .0
    }

    pub(super) fn response_request_with_tier(
        &self,
        model_id: &str,
        messages: &[ChatMessage],
        tools: &[ToolDefinition],
        system: &str,
        is_chatgpt_mode: bool,
        service_tier: Option<&str>,
    ) -> (Value, Option<PersistentTurnState>) {
        let hosted_tools =
            native_web_search::hosted_tools_for_request(model_id, is_chatgpt_mode, tools);
        let api_reasoning_effort = self.desired_api_reasoning_effort(model_id);
        let input = Self::response_input(
            messages,
            tools,
            hosted_tools.is_empty(),
            !is_chatgpt_mode
                && persistent_reasoning::supported(model_id, api_reasoning_effort.as_deref()),
            !is_chatgpt_web_model(model_id) && model_supports_additional_tools(model_id),
        );
        let tools = native_web_search::without_local_websearch(tools, &hosted_tools);
        let mut api_tools = build_tools(&tools);
        api_tools.extend(hosted_tools);
        let native_compaction_threshold = self.native_compaction_threshold_for_model(model_id);
        let mut request = Self::build_response_request(
            model_id,
            system.to_string(),
            input,
            &api_tools,
            is_chatgpt_mode,
            self.max_output_tokens,
            api_reasoning_effort.as_deref(),
            service_tier,
            Some(&self.cache_routing_key()),
            self.prompt_cache_retention.as_deref(),
            native_compaction_threshold,
        );
        let persistent =
            Self::apply_client_budget(&mut request, messages, api_reasoning_effort.as_deref());
        (request, persistent)
    }

    pub(super) fn response_input(
        messages: &[ChatMessage],
        tools: &[ToolDefinition],
        downgrade_search: bool,
        persistent: bool,
        deferred_tools: bool,
    ) -> Vec<Value> {
        let mut input = jcode_base::provider::openai_request::build_responses_input_for_route(
            messages, persistent, true,
        );
        if deferred_tools {
            insert_additional_tools(&mut input, messages, tools);
        }
        if downgrade_search {
            native_web_search::downgrade_web_search_calls(&mut input);
        }
        input
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "request construction threads explicit per-request OpenAI settings without hidden state"
    )]
    pub(super) fn build_response_request<'a>(
        model_id: &str,
        instructions: String,
        input: impl Into<std::borrow::Cow<'a, [Value]>>,
        api_tools: &[Value],
        is_chatgpt_mode: bool,
        max_output_tokens: Option<u32>,
        reasoning_effort: Option<&str>,
        service_tier: Option<&str>,
        prompt_cache_key: Option<&str>,
        prompt_cache_retention: Option<&str>,
        native_compaction_threshold: Option<usize>,
    ) -> Value {
        let mut tools = api_tools.to_vec();
        let persistent = persistent_reasoning::supported(model_id, reasoning_effort);
        // The hosted `image_generation` tool is only available to general
        // ChatGPT/GPT models on the Responses backend. Codex models
        // (`*-codex*`) reject unknown hosted tools, so don't attach it for them.
        if is_chatgpt_mode && model_supports_image_generation(model_id) {
            tools.push(serde_json::json!({ "type": "image_generation" }));
        }

        let mut input = input.into();
        // On these models top-level instructions trail the cacheable history.
        // Keep stable guidance in history, including on previous_response_id
        // continuations. Retain the string field for the ChatGPT endpoint.
        let instructions = if !instructions.is_empty()
            && ["gpt-6.2-astra", "gpt-6.2-sol", "gpt-6.3-astra"]
                .iter()
                .any(|family| {
                    model_id == *family
                        || model_id
                            .strip_prefix(family)
                            .is_some_and(|s| s.starts_with('-'))
                }) {
            input.to_mut().insert(
                0,
                serde_json::json!({"role": "developer", "content": instructions}),
            );
            String::new()
        } else {
            instructions
        };
        // Persistent is a Jcode mode, never a wire effort, even during model switches.
        let reasoning = if persistent && is_chatgpt_mode {
            // Codex ModelInfo::resolve_reasoning_effort maps Persistent to
            // "disabled". The ChatGPT gateway rejects a hosted clock.
            Some(openai_stream_runtime::reasoning_payload("disabled"))
        } else if persistent {
            persistent_reasoning::configure(input.to_mut(), &mut tools)
        } else {
            reasoning_effort
                .filter(|e| *e != "persistent")
                .map(openai_stream_runtime::reasoning_payload)
        };
        // Move the input and tool arrays directly into the envelope. json!
        // would serialize owned Values and clone the entire history.
        let mut request = Value::Object(
            [
                ("model", Value::from(model_id)),
                ("instructions", Value::String(instructions)),
                ("input", Value::Array(input.into_owned())),
                ("tools", Value::Array(tools)),
                (
                    "tool_choice",
                    Value::from(if jcode_provider_core::tools_forbidden() {
                        "none"
                    } else {
                        "auto"
                    }),
                ),
                ("parallel_tool_calls", Value::Bool(true)),
                ("stream", Value::Bool(true)),
                ("store", Value::Bool(false)),
                (
                    "include",
                    serde_json::json!(["reasoning.encrypted_content"]),
                ),
            ]
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect(),
        );

        if !is_chatgpt_mode && let Some(max_output_tokens) = max_output_tokens {
            request["max_output_tokens"] = serde_json::json!(max_output_tokens);
        }

        if let Some(reasoning) = reasoning {
            request["reasoning"] = reasoning;
        }

        // The provider filters against the actual request model before building.
        if let Some(service_tier) = service_tier {
            request["service_tier"] = serde_json::json!(service_tier);
        }

        if let Some(compact_threshold) = native_compaction_threshold {
            request["context_management"] = serde_json::json!([
                {
                    "type": "compaction",
                    "compact_threshold": compact_threshold,
                }
            ]);
        }

        // Codex sends this for OAuth too. ChatGPT additionally derives cache
        // affinity from the matching session-id transport header.
        if let Some(key) = prompt_cache_key {
            request["prompt_cache_key"] = serde_json::json!(key);
        }
        if !is_chatgpt_mode
            && let Some(retention) =
                Self::effective_prompt_cache_retention(model_id, prompt_cache_retention)
        {
            request["prompt_cache_retention"] = serde_json::json!(retention);
        }

        request
    }
}
