use super::*;

impl OpenAIProvider {
    /// The API effort the user configuration selects for `model`, before the
    /// cache-preserving timeline may hold it at an older baseline.
    pub(super) fn desired_api_reasoning_effort(&self, model: &str) -> Option<String> {
        let reasoning_effort = self
            .reasoning_effort
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
            // No explicit user effort: fall back to the model's jcode-side
            // default (e.g. `low` for GPT-5.6 Sol).
            .or_else(|| Self::default_reasoning_effort_for_model(model));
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
        let compaction_blocked = request.get("context_management").is_some()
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
        responses_effort::apply_to_request(request, messages, &plan);
        plan
    }

    /// Shared request settings keep speculative warmup and foreground generation
    /// identical even when reasoning, tools, cache policy, or service tier change.
    pub(super) async fn response_request<'a>(
        &self,
        input: impl Into<std::borrow::Cow<'a, [Value]>>,
        tools: &[ToolDefinition],
        system: &str,
    ) -> Result<(Value, Option<String>)> {
        let model_id = self.model_id().await;
        let credentials = self.credentials.read().await;
        let (tier, route) = self.request_speed_tier(&model_id, &credentials)?;
        let request = self.response_request_with_tier(
            &model_id,
            input,
            tools,
            system,
            Self::is_chatgpt_mode(&credentials),
            tier.as_deref(),
        );
        Ok((request, route))
    }

    #[cfg(test)]
    pub(super) fn response_request_for_model<'a>(
        &self,
        model_id: &str,
        input: impl Into<std::borrow::Cow<'a, [Value]>>,
        tools: &[ToolDefinition],
        system: &str,
        is_chatgpt_mode: bool,
    ) -> Value {
        let tier = self.effective_service_tier(model_id);
        self.response_request_with_tier(
            model_id,
            input,
            tools,
            system,
            is_chatgpt_mode,
            tier.as_deref(),
        )
    }

    pub(super) fn response_request_with_tier<'a>(
        &self,
        model_id: &str,
        input: impl Into<std::borrow::Cow<'a, [Value]>>,
        tools: &[ToolDefinition],
        system: &str,
        is_chatgpt_mode: bool,
        service_tier: Option<&str>,
    ) -> Value {
        let hosted_tools =
            native_web_search::hosted_tools_for_request(model_id, is_chatgpt_mode, tools);
        let tools = native_web_search::without_local_websearch(tools, &hosted_tools);
        let mut api_tools = build_tools(&tools);
        api_tools.extend(hosted_tools);
        let api_reasoning_effort = self.desired_api_reasoning_effort(model_id);
        let native_compaction_threshold = self.native_compaction_threshold_for_model(model_id);
        Self::build_response_request(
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
        )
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
        // The hosted `image_generation` tool is only available to general
        // ChatGPT/GPT models on the Responses backend. Codex models
        // (`*-codex*`) reject unknown hosted tools, so don't attach it for them.
        if is_chatgpt_mode && model_supports_image_generation(model_id) {
            tools.push(serde_json::json!({ "type": "image_generation" }));
        }

        let mut input = input.into();
        // GPT-6.2 renders top-level instructions after the cacheable history.
        // Keep stable guidance in history, including on previous_response_id
        // continuations. Retain the string field for the ChatGPT endpoint.
        let instructions = if !instructions.is_empty()
            && ["gpt-6.2-astra", "gpt-6.2-sol"].iter().any(|family| {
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
                ("parallel_tool_calls", Value::Bool(false)),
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

        if let Some(effort) = reasoning_effort {
            request["reasoning"] = openai_stream_runtime::reasoning_payload(effort);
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
