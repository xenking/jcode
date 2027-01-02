use super::*;
use std::borrow::Cow;

const MAX_SCHEMA_RETRIES_PER_TURN: u8 = 3;

#[derive(Default)]
pub(super) struct McpSchemaRetries {
    retries: u8,
    saw_output: bool,
}

pub(super) enum SchemaNotice<'a> {
    Terminal(bool),
    Stream(&'a crate::stream_batching::BatchingSender),
}

impl McpSchemaRetries {
    pub(super) fn begin_attempt(&mut self) {
        self.saw_output = false;
    }

    pub(super) fn stream_failure<'a>(
        &mut self,
        item: &'a Result<StreamEvent>,
    ) -> Option<Cow<'a, str>> {
        use jcode_provider_core::attempt_tracker::{
            stream_event_commits_work, stream_event_is_replay_visible,
        };

        if self.saw_output || self.retries >= MAX_SCHEMA_RETRIES_PER_TURN {
            return None;
        }
        match item {
            Ok(StreamEvent::Error { message, .. }) => Some(Cow::Borrowed(message)),
            Err(error) => Some(Cow::Owned(crate::util::format_error_chain(error))),
            Ok(StreamEvent::ResolvedModel { .. } | StreamEvent::ServiceTier { .. }) => None,
            Ok(StreamEvent::ProviderNative { provider, item })
                if provider == "openai"
                    && jcode_message_types::provider_native::is_openai_timing_item(item) =>
            {
                None
            }
            Ok(event) => {
                self.saw_output =
                    stream_event_is_replay_visible(event) || stream_event_commits_work(event);
                None
            }
        }
    }
}

fn rejected_function(message: &str) -> Option<&str> {
    let (_, detail) = message.split_once("Invalid schema for function ")?;
    let quote = ["'", "\\\"", "\""]
        .into_iter()
        .find(|q| detail.starts_with(q))?;
    let (name, suffix) = detail.strip_prefix(quote)?.split_once(quote)?;
    (suffix.starts_with(':')
        && name.starts_with("mcp__")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'))
    .then_some(name)
}

fn is_reference(block: &ContentBlock, predicate: impl FnOnce(&str) -> bool) -> bool {
    matches!(block, ContentBlock::ToolReference { tool_name, .. } if predicate(tool_name))
}

impl Agent {
    pub(super) fn deferred_tool_references(&self, messages: &[Message]) -> HashSet<String> {
        if !self.provider.supports_deferred_tools() {
            return HashSet::new();
        }
        messages
            .iter()
            .flat_map(|message| message.content.iter())
            .filter_map(|block| match block {
                ContentBlock::ToolReference { tool_name, .. } => Some(tool_name.clone()),
                _ => None,
            })
            .collect()
    }

    pub(super) fn retry_rejected_mcp_schema(
        &mut self,
        retries: &mut McpSchemaRetries,
        error: &str,
        tools: &[ToolDefinition],
        deferred_references: &HashSet<String>,
        notice: SchemaNotice<'_>,
    ) -> bool {
        if retries.retries >= MAX_SCHEMA_RETRIES_PER_TURN
            || retries.saw_output
            || self.provider.owns_agent_loop()
            || self.provider.handles_tools_internally()
            || self.provider.relays_remote_agent_activity()
        {
            return false;
        }
        let Some(name) = rejected_function(error) else {
            return false;
        };
        if !(tools.iter().any(|tool| tool.name == name) || deferred_references.contains(name))
            || !self.rejected_mcp_tools.insert(name.to_owned())
        {
            return false;
        }
        retries.retries += 1;
        let content = format!(
            "MCP tool {name} disabled for this session because the provider rejected its function schema."
        );
        self.add_message_with_display_role_context(
            Role::User,
            vec![ContentBlock::Text {
                text: content.clone(),
                cache_control: None,
            }],
            Some(crate::session::StoredDisplayRole::System),
        );
        logging::warn(&content);
        match notice {
            SchemaNotice::Terminal(true) => crate::terminal_println!("{content}"),
            SchemaNotice::Terminal(false) => {}
            SchemaNotice::Stream(tx) => {
                let event = ServerEvent::SoftInterruptInjected {
                    content,
                    display_role: Some("system".into()),
                    author: None,
                    timestamp_ms: self
                        .session
                        .last_message()
                        .and_then(|m| m.timestamp)
                        .map(|timestamp| timestamp.timestamp_millis()),
                    point: "context".into(),
                    tools_skipped: None,
                    client_ids: Vec::new(),
                };
                if tx.send(event).is_err() {
                    logging::debug("MCP schema notice receiver disconnected");
                }
            }
        }
        true
    }

    pub(super) fn without_rejected_mcp_tools(&self, mut tools: ToolSnapshot) -> ToolSnapshot {
        if !self.rejected_mcp_tools.is_empty()
            && tools
                .iter()
                .any(|tool| self.rejected_mcp_tools.contains(&tool.name))
        {
            Arc::make_mut(&mut tools).retain(|tool| !self.rejected_mcp_tools.contains(&tool.name));
        }
        tools
    }

    pub(super) fn remove_rejected_mcp_references(&self, messages: &mut [Message]) {
        if self.rejected_mcp_tools.is_empty() {
            return;
        }
        let rejected = |block: &ContentBlock| {
            is_reference(block, |name| self.rejected_mcp_tools.contains(name))
        };
        for message in messages {
            if message.content.iter().any(rejected) {
                message.content.retain(|block| !rejected(block));
            }
        }
    }
}
