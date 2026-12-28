//! Provider transport prewarming and post-compaction request metadata.

use super::*;

impl Agent {
    pub(super) fn stream_cache_request_event(
        &self,
        send_messages: &[Message],
        durable_message_count: usize,
        tools: &[ToolDefinition],
        split_prompt: &crate::prompt::SplitSystemPrompt,
    ) -> ServerEvent {
        let dynamic_is_tail = matches!(
            jcode_provider_core::parse_provider_hint(self.provider.name()),
            Some(jcode_provider_core::ActiveProvider::Claude)
        );
        // Claude receives the dynamic block after the transcript, so it
        // belongs to the request-only tail of the cache signature. Request-only
        // messages inside the durable range (the direct Claude trailing plan,
        // followed by persisted memory) are absent from the next request too.
        let durable_range = &send_messages[..durable_message_count];
        let mut ephemeral_signature_messages: Vec<Message> = durable_range
            .iter()
            .filter(|message| message.is_request_only())
            .chain(&send_messages[durable_message_count..])
            .cloned()
            .collect();
        let durable: std::borrow::Cow<'_, [Message]> =
            if durable_range.iter().any(Message::is_request_only) {
                durable_range
                    .iter()
                    .filter(|message| !message.is_request_only())
                    .cloned()
                    .collect::<Vec<_>>()
                    .into()
            } else {
                durable_range.into()
            };
        if dynamic_is_tail && !split_prompt.dynamic_part.is_empty() {
            let mut dynamic = Message::user(&split_prompt.dynamic_part);
            dynamic.timestamp = None;
            ephemeral_signature_messages.push(dynamic);
        }
        let system_signature_text = if dynamic_is_tail || split_prompt.dynamic_part.is_empty() {
            std::borrow::Cow::Borrowed(split_prompt.static_part.as_str())
        } else {
            std::borrow::Cow::Owned(format!(
                "{}\n\n{}",
                split_prompt.static_part, split_prompt.dynamic_part
            ))
        };
        kv_cache_request_event(
            &durable,
            tools,
            &system_signature_text,
            &ephemeral_signature_messages,
        )
    }

    /// The gateway reconciles the active transcript. ACP takes only visible user input.
    pub(in crate::agent) async fn native_agent_messages(&mut self) -> Vec<Message> {
        if self.provider.name() == "serverless" {
            self.preflight_relay_context();
            let messages = self.gateway_continuation_history().await;
            return if messages
                .last()
                .is_some_and(|message| message.role == Role::User)
            {
                messages
            } else {
                Vec::new()
            };
        }
        let visible = self.session.visible_conversation_messages();
        let Some((latest, history)) = visible.split_last() else {
            return Vec::new();
        };
        if latest.role != Role::User {
            return Vec::new();
        }
        let mut task = latest.to_provider_message();
        if self.provider.name().eq_ignore_ascii_case("antigravity") {
            // The native session knows its own turns, not turns completed by a
            // different provider. Only bridge the immediately preceding stint.
            let snapshots = self.session.env_snapshots();
            let last_other = snapshots
                .iter()
                .rposition(|s| !s.provider.eq_ignore_ascii_case("antigravity"));
            if let Some(last_other) = last_other
                && let Some(entered) = snapshots.get(last_other + 1)
                && !history.iter().any(|m| {
                    m.role == Role::Assistant
                        && m.timestamp.is_some_and(|t| t >= entered.captured_at)
                })
            {
                let left = snapshots[..last_other]
                    .iter()
                    .rposition(|s| s.provider.eq_ignore_ascii_case("antigravity"))
                    .map(|i| snapshots[i + 1].captured_at);
                let mut excerpts = Vec::new();
                let mut remaining = 8192;
                for message in history
                    .iter()
                    .rev()
                    .filter(|m| left.is_none_or(|left| m.timestamp.is_some_and(|t| t >= left)))
                {
                    for block in message.content.iter().rev() {
                        if let ContentBlock::Text { text, .. } = block
                            && !text.trim().is_empty()
                            && remaining > 0
                        {
                            let snippet: String = text.chars().take(remaining.min(2048)).collect();
                            remaining = remaining.saturating_sub(snippet.chars().count() + 16);
                            excerpts.push(format!("{:?}: {snippet}", message.role));
                        }
                    }
                    if remaining == 0 {
                        break;
                    }
                }
                if !excerpts.is_empty() {
                    excerpts.reverse();
                    let text = format!(
                        "Recent conversation before switching providers (background only):\n{}\nCurrent user task follows.",
                        excerpts.join("\n")
                    );
                    task.content.insert(
                        0,
                        ContentBlock::Text {
                            text,
                            cache_control: None,
                        },
                    );
                }
            }
        }
        vec![task]
    }

    /// The remote loop builds its own tools. Do not send the local registry,
    /// but let the serverless provider see the policy-checked renderer marker
    /// it needs to opt this request into an interactive response.
    pub(in crate::agent) async fn native_agent_request(
        &mut self,
    ) -> (ToolSnapshot, crate::prompt::SplitSystemPrompt, Vec<Message>) {
        let mut tools = ToolSnapshot::default();
        if self.provider.name() == "serverless" {
            self.add_inline_html(&mut tools);
        }
        (
            tools,
            self.native_agent_system_prompt(),
            self.native_agent_messages().await,
        )
    }

    pub(in crate::agent) fn native_agent_system_prompt(&self) -> crate::prompt::SplitSystemPrompt {
        crate::prompt::SplitSystemPrompt {
            static_part: if self.provider.name() == "serverless" {
                self.session.system_prompt().unwrap_or_default().to_owned()
            } else {
                String::new()
            },
            dynamic_part: String::new(),
        }
    }

    pub(in crate::agent) fn bind_provider_workspace(&self) {
        if let Some(dir) = self.working_dir() {
            self.provider.set_working_dir(std::path::Path::new(dir));
        } else if let Ok(dir) = std::env::current_dir() {
            self.provider.set_working_dir(&dir);
        }
    }

    pub(in crate::agent) async fn prepare_stream_request(
        &mut self,
        event_tx: &crate::stream_batching::BatchingSender,
    ) -> Result<(ToolSnapshot, crate::prompt::SplitSystemPrompt, Vec<Message>)> {
        self.bind_provider_workspace();
        if self.provider.owns_agent_loop() {
            return Ok(self.native_agent_request().await);
        }
        // Start provider transport setup before deriving and potentially
        // compacting the request history. This is the first point where the
        // stable request settings are available.
        let mut tools = self.tool_definitions().await;
        self.freeze_static_prompt();
        self.record_prompt_inputs()?;
        let mut split_prompt = self.build_system_prompt_split(None);
        if !self.is_swarm_worker() {
            self.provider
                .prewarm(&tools, &split_prompt.static_part)
                .await;
        }
        let (mut messages, compaction_event) = self.messages_for_provider(Some(event_tx)).await?;
        if let Some(event) = compaction_event {
            let mut notification = crate::compaction::compaction_server_event(&event);
            if let ServerEvent::Compaction { divider, .. } = &mut notification
                && let Some(notice) = self.route_switch_compaction_notice(&event)
            {
                logging::info(&notice);
                *divider = Some(notice);
            }
            self.cache_tracker.reset();
            self.kv_cache_monitor.reset();
            self.tool_lock.unlock();
            logging::info(&format!(
                "Context compacted ({}{})",
                event.trigger,
                event
                    .pre_tokens
                    .map(|t| format!(" {} tokens", t))
                    .unwrap_or_default()
            ));
            let _ = event_tx.send(notification);
            if let Some(usage) = crate::agent::compaction_context_usage_event(
                event.post_tokens,
                Some(self.effective_context_budget().await),
            ) {
                let _ = event_tx.send(usage);
            }
            tools = self.tool_definitions().await;
            split_prompt = self.build_system_prompt_split(None);
        }

        let tools = self.prepare_tools_for_request(tools, &mut messages)?;
        Ok((tools, split_prompt, messages))
    }
}
